//! Enclave runtime implementation

use crate::error::{EnclaveInitError, TeeError, TeeResult};
#[cfg(feature = "tee-sgx")]
use crate::sgx::VerifiedSgxEvidence;
#[cfg(feature = "tee-sgx")]
use crate::sgx_quote_service::{self, QuoteServiceConfig};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
#[cfg(any(feature = "tee-sgx", test, feature = "tee-sgx-sim"))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(feature = "tee-sgx")]
use std::time::Instant;
use tracing::{debug, error, info, warn};

/// Enclave configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnclaveConfig {
    /// Path to store sealed data
    pub sealed_data_path: PathBuf,
    /// Enable debug mode (allows inspection of enclave memory)
    pub debug_mode: bool,
    /// Maximum heap size for the enclave (in MB)
    pub heap_size_mb: usize,
    /// Number of TCS (Thread Control Structures)
    pub tcs_count: usize,
    /// Enable simulation mode
    pub simulation: bool,
    /// Expected MRENCLAVE for verification (optional, for production)
    pub expected_mrenclave: Option<[u8; 32]>,
    /// Expected MRSIGNER for verification (optional)
    pub expected_mrsigner: Option<[u8; 32]>,
    /// Allow debug mode in production (default: false)
    pub allow_debug_in_production: bool,
    /// Minimum ISV SVN (security version) allowed
    pub min_isv_svn: u16,
}

impl Default for EnclaveConfig {
    fn default() -> Self {
        Self {
            sealed_data_path: PathBuf::from("./tee_data"),
            debug_mode: false,
            heap_size_mb: 256,
            tcs_count: 4,
            simulation: false,
            expected_mrenclave: None,
            expected_mrsigner: None,
            allow_debug_in_production: false,
            min_isv_svn: 1,
        }
    }
}

impl EnclaveConfig {
    /// Validate the configuration
    pub fn validate(&self) -> TeeResult<()> {
        // Validate heap size
        if self.heap_size_mb == 0 || self.heap_size_mb > 4096 {
            return Err(TeeError::enclave_init_error(
                EnclaveInitError::InvalidConfiguration,
                format!(
                    "Invalid heap_size_mb: {}, must be between 1 and 4096",
                    self.heap_size_mb
                ),
            ));
        }

        // Validate TCS count
        if self.tcs_count == 0 || self.tcs_count > 256 {
            return Err(TeeError::enclave_init_error(
                EnclaveInitError::InvalidConfiguration,
                format!(
                    "Invalid tcs_count: {}, must be between 1 and 256",
                    self.tcs_count
                ),
            ));
        }

        // Validate sealed data path
        if self.sealed_data_path.as_os_str().is_empty() {
            return Err(TeeError::enclave_init_error(
                EnclaveInitError::InvalidConfiguration,
                "sealed_data_path cannot be empty",
            ));
        }

        // Check debug mode restrictions
        if self.debug_mode && !self.simulation && !self.allow_debug_in_production {
            return Err(TeeError::enclave_init_error(
                EnclaveInitError::DebugNotAllowed,
                "Debug mode not allowed in production (set allow_debug_in_production=true to override)",
            ));
        }

        Ok(())
    }

    /// Check if MRENCLAVE verification is required
    pub fn requires_mrenclave_verification(&self) -> bool {
        self.expected_mrenclave.is_some() && !self.simulation
    }

    /// Check if MRSIGNER verification is required
    pub fn requires_mrsigner_verification(&self) -> bool {
        self.expected_mrsigner.is_some() && !self.simulation
    }
}

/// Current state of the enclave
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnclaveState {
    /// Enclave not initialized
    Uninitialized,
    /// Enclave is initializing
    Initializing,
    /// Enclave is ready for operations
    Ready,
    /// Enclave encountered an error
    Error,
    /// Enclave is shutting down
    ShuttingDown,
}

/// Detailed initialization result
#[derive(Debug, Clone)]
pub struct InitResult {
    /// Final enclave state after initialization
    pub state: EnclaveState,
    /// Whether the sealing key was successfully derived
    pub sealing_key_derived: bool,
    /// Whether the monotonic counter was successfully loaded
    pub counter_loaded: bool,
    /// Whether hardware attestation is available on this system
    pub hardware_attestation_available: bool,
}

/// Per-request quote cache bounds (strict hardware mode only).
///
/// A small bounded cache of per-request verified quotes. Each entry exists
/// so a repeated attestation of the same report data (e.g. the fixed privacy
/// submission literal) does not hit the operator quote service every time;
/// entries expire so renewed DCAP verification happens periodically.
#[cfg(feature = "tee-sgx")]
const QUOTE_CACHE_MAX_ENTRIES: usize = 8;
#[cfg(feature = "tee-sgx")]
const QUOTE_CACHE_TTL_SECS: u64 = 60;

/// Cache entry for one verified per-request quote.
#[cfg(feature = "tee-sgx")]
struct QuoteCacheEntry {
    report_data: [u8; 64],
    evidence: VerifiedSgxEvidence,
    created: Instant,
}

/// TEE Enclave runtime
pub struct TeeEnclave {
    config: EnclaveConfig,
    state: RwLock<EnclaveState>,
    /// Enclave-specific sealing key (derived from hardware or simulated)
    sealing_key: RwLock<Option<zeroize::Zeroizing<[u8; 32]>>>,
    /// Monotonic counter for replay protection
    monotonic_counter: RwLock<u64>,
    /// Initialization error details (if any)
    init_error: RwLock<Option<String>>,
    /// Verified SGX quote evidence (strict hardware mode only).
    #[cfg(feature = "tee-sgx")]
    sgx_evidence: RwLock<Option<VerifiedSgxEvidence>>,
    /// Verified per-request quotes from the operator quote service
    /// (strict hardware mode only).
    #[cfg(feature = "tee-sgx")]
    quote_cache: RwLock<Vec<QuoteCacheEntry>>,
}

impl TeeEnclave {
    /// Create a new TEE enclave with the given configuration
    pub fn new(config: EnclaveConfig) -> Self {
        Self {
            config,
            state: RwLock::new(EnclaveState::Uninitialized),
            sealing_key: RwLock::new(None),
            monotonic_counter: RwLock::new(0),
            init_error: RwLock::new(None),
            #[cfg(feature = "tee-sgx")]
            sgx_evidence: RwLock::new(None),
            #[cfg(feature = "tee-sgx")]
            quote_cache: RwLock::new(Vec::new()),
        }
    }

    /// Initialize the enclave with comprehensive error handling
    pub fn initialize(&self) -> TeeResult<InitResult> {
        let mut state = self.state.write();

        // Check if already initialized
        if *state != EnclaveState::Uninitialized {
            return Err(TeeError::EnclaveInitError {
                error: EnclaveInitError::AlreadyInitialized,
                context: format!("Current state: {:?}", *state),
            });
        }

        *state = EnclaveState::Initializing;
        drop(state); // Release lock during initialization

        info!(
            "Initializing TEE enclave (simulation={})",
            self.config.simulation
        );

        // Step 1: Validate configuration
        if let Err(e) = self.config.validate() {
            self.set_error_state(format!("Configuration validation failed: {e}"));
            return Err(e);
        }

        // Step 2: Create sealed data directory
        if let Err(e) = self.create_sealed_data_directory() {
            self.set_error_state(format!("Directory creation failed: {e}"));
            return Err(e);
        }

        // Step 3: Initialize sealing key
        let sealing_key = match self.derive_sealing_key() {
            Ok(key) => {
                debug!("Successfully derived sealing key");
                key
            }
            Err(e) => {
                self.set_error_state(format!("Sealing key derivation failed: {e}"));
                if matches!(e, TeeError::EnclaveInitError { .. }) {
                    return Err(e);
                }
                return Err(TeeError::enclave_init_error(
                    EnclaveInitError::SealingKeyDerivationFailed,
                    e.to_string(),
                ));
            }
        };
        *self.sealing_key.write() = Some(zeroize::Zeroizing::new(sealing_key));

        // Step 4: Load monotonic counter.
        // A04: fail closed — a corrupt/unreadable counter must not reset to 0
        // while still entering Ready (that weakens sealed-blob rollback protection).
        // Missing counter file is OK (first boot); load_monotonic_counter returns Ok.
        self.load_monotonic_counter().map_err(|e| {
            self.set_error_state(format!("Monotonic counter load failed: {e}"));
            e
        })?;
        debug!("Successfully loaded monotonic counter");

        // Step 4b: Load / initialize the external rollback floor witness (T43).
        //
        // The floor is a small file persisted next to the counter file that
        // records the highest counter covered by a successful seal. It is an
        // independent witness of the counter history:
        // * floor missing + no counter file  -> first boot: record floor = 0;
        // * floor missing + counter history   -> contradiction (legacy
        //   pre-floor directory, or the floor was deleted to weaken rollback
        //   detection) -> fail closed, do not silently adopt 0;
        // * floor corrupt                     -> fail closed (A04-style);
        // * floor ahead of the loaded counter -> the sealed-data state was
        //   rolled back. Initialization is allowed to continue (the counter
        //   file may legitimately be missing on first boot), but the mismatch
        //   is logged and every subsequent `SealedKey::unseal` fails closed.
        let counter_file_existed = self.counter_file_path().exists();
        let floor_path = crate::enclave::rollback_floor::floor_path(&self.config.sealed_data_path);
        match crate::enclave::rollback_floor::load(&floor_path) {
            Ok(None) => {
                if counter_file_existed {
                    let context = format!(
                        "monotonic counter file exists at {:?} but the rollback floor witness {floor_path:?} is missing \
                         (legacy pre-floor directory or deleted floor); refusing to initialize — \
                         restore the floor file or migrate the sealed-data directory",
                        self.counter_file_path()
                    );
                    self.set_error_state(format!("Rollback floor invalid: {context}"));
                    return Err(TeeError::enclave_init_error(
                        EnclaveInitError::RollbackFloorInvalid,
                        context,
                    ));
                }
                crate::enclave::rollback_floor::store(&floor_path, 0).map_err(|e| {
                    let context = format!("failed to initialize rollback floor witness: {e}");
                    self.set_error_state(context.clone());
                    TeeError::enclave_init_error(EnclaveInitError::RollbackFloorInvalid, context)
                })?;
                info!("Initialized rollback floor witness at {floor_path:?} (floor = 0)");
            }
            Ok(Some(floor_value)) => {
                let counter_value = *self.monotonic_counter.read();
                if floor_value > counter_value {
                    warn!(
                        "rollback floor witness ({floor_value}) is ahead of the loaded monotonic counter ({counter_value}): \
                         the sealed-data state was likely rolled back; unseal operations will fail closed"
                    );
                }
                debug!("Loaded rollback floor witness: {floor_value}");
            }
            Err(e) => {
                let context = format!("failed to load rollback floor witness {floor_path:?}: {e}");
                self.set_error_state(context.clone());
                return Err(TeeError::enclave_init_error(
                    EnclaveInitError::RollbackFloorInvalid,
                    context,
                ));
            }
        }

        // Step 5: Check hardware attestation availability
        let hw_attestation_available = self.check_hardware_attestation();

        // Finalize state
        *self.state.write() = EnclaveState::Ready;
        info!("TEE enclave initialized successfully");

        Ok(InitResult {
            state: EnclaveState::Ready,
            sealing_key_derived: true,
            counter_loaded: true,
            hardware_attestation_available: hw_attestation_available,
        })
    }

    /// Create the sealed data directory with secure permissions
    fn create_sealed_data_directory(&self) -> TeeResult<()> {
        let path = &self.config.sealed_data_path;

        if path.exists() {
            // Verify it's a directory and we have write permissions
            if !path.is_dir() {
                return Err(TeeError::enclave_init_error(
                    EnclaveInitError::DirectoryCreationFailed,
                    format!("Path exists but is not a directory: {path:?}"),
                ));
            }

            // Test write permissions
            let test_file = path.join(".write_test");
            match std::fs::File::create(&test_file) {
                Ok(_) => {
                    let _ = std::fs::remove_file(&test_file);
                }
                Err(e) => {
                    return Err(TeeError::enclave_init_error(
                        EnclaveInitError::DirectoryCreationFailed,
                        format!("Directory not writable: {path:?} - {e}"),
                    ));
                }
            }

            // Harden permissions on existing sealed-data directories as well.
            if let Err(e) = crate::fs_acl::restrict_owner_only(path) {
                warn!("Failed to set directory permissions: {e}");
            }

            return Ok(());
        }

        // Create directory with restricted permissions
        match std::fs::create_dir_all(path) {
            Ok(()) => {
                if let Err(e) = crate::fs_acl::restrict_owner_only(path) {
                    warn!("Failed to set directory permissions: {e}");
                }
                debug!("Created sealed data directory: {path:?}");
                Ok(())
            }
            Err(e) => Err(TeeError::enclave_init_error(
                EnclaveInitError::DirectoryCreationFailed,
                format!("Failed to create {path:?}: {e}"),
            )),
        }
    }

    /// Set error state with message
    fn set_error_state(&self, error_msg: String) {
        error!("Enclave initialization error: {error_msg}");
        *self.state.write() = EnclaveState::Error;
        *self.init_error.write() = Some(error_msg);
    }

    /// Check if hardware attestation is available
    fn check_hardware_attestation(&self) -> bool {
        #[cfg(feature = "tee-sgx")]
        {
            if self.config.simulation {
                debug!("hardware attestation unavailable because enclave is in simulation mode");
                return false;
            }

            self.sgx_evidence.read().is_some()
        }
        #[cfg(not(feature = "tee-sgx"))]
        {
            false
        }
    }

    /// Get the last initialization error if any
    pub fn last_init_error(&self) -> Option<String> {
        self.init_error.read().clone()
    }

    /// Check if the enclave is ready
    pub fn is_ready(&self) -> bool {
        *self.state.read() == EnclaveState::Ready
    }

    /// Get current enclave state
    pub fn state(&self) -> EnclaveState {
        *self.state.read()
    }

    /// Get the enclave configuration
    pub fn config(&self) -> &EnclaveConfig {
        &self.config
    }

    #[cfg(feature = "tee-sgx")]
    pub(crate) fn sgx_evidence(&self) -> Option<VerifiedSgxEvidence> {
        self.sgx_evidence.read().clone()
    }

    /// Get the sealing key (only available inside enclave).
    /// Returns `Zeroizing` so callers do not hold a plaintext copy after drop.
    ///
    /// Refused unless the enclave is `Ready`: a failed or shut-down enclave
    /// must not hand out the key it derived earlier.
    pub(crate) fn sealing_key(&self) -> TeeResult<zeroize::Zeroizing<[u8; 32]>> {
        if !self.is_ready() {
            return Err(TeeError::EnclaveNotInitialized);
        }
        self.sealing_key
            .read()
            .as_ref()
            .map(|key| zeroize::Zeroizing::new(**key))
            .ok_or(TeeError::EnclaveNotInitialized)
    }

    /// Obtain hardware-verified SGX evidence for a specific `report_data`.
    ///
    /// Order of attempts (all fail closed, none downgrade):
    /// 1. init-time evidence when its report data already matches (R16);
    /// 2. an unexpired cached quote verified earlier for this report data;
    /// 3. the operator quote service handshake (`NEO_TEE_SGX_QUOTE_SERVICE=1`):
    ///    publish the report data, wait for a fresh quote, then DCAP-verify it
    ///    and bind its identity to the init-time enclave evidence.
    ///
    /// R16 is preserved: a returned evidence always carries hardware-verified
    /// report data equal to the request — initialization evidence is never
    /// re-presented as proof of a different request.
    #[cfg(feature = "tee-sgx")]
    pub(crate) fn attest_fresh_evidence(
        &self,
        report_data: &[u8; 64],
    ) -> TeeResult<VerifiedSgxEvidence> {
        let init = self.sgx_evidence().ok_or_else(|| {
            TeeError::AttestationFailed(
                "strict SGX mode requires verified initialization evidence before \
                 per-request attestation"
                    .to_string(),
            )
        })?;
        if init.report_data == *report_data {
            return Ok(init);
        }

        if let Some(cached) = self.cached_quote(report_data) {
            return Ok(cached);
        }

        if !sgx_quote_service::enabled_from_env() {
            return Err(TeeError::AttestationFailed(
                "per-request SGX attestation requires an operator quote service: \
                 set NEO_TEE_SGX_QUOTE_SERVICE=1 and run a DCAP quote generator sidecar \
                 (see docs/tee-sgx-quote-service.md)"
                    .to_string(),
            ));
        }

        let service = QuoteServiceConfig::from_env(&self.config.sealed_data_path);
        sgx_quote_service::write_quote_request(&service, report_data)?;
        let previous_quote = self
            .quote_cache
            .read()
            .iter()
            .find(|entry| entry.report_data == *report_data)
            .map(|entry| entry.evidence.quote.clone());
        let quote = sgx_quote_service::poll_for_matching_quote(
            &service,
            report_data,
            previous_quote.as_deref(),
        )?;

        let evidence = crate::sgx::verify_quote_evidence(
            &quote,
            self.config.expected_mrenclave,
            self.config.expected_mrsigner,
            self.config.min_isv_svn,
            self.config.allow_debug_in_production,
        )?;
        Self::verify_fresh_quote_identity(&init, &evidence)?;

        let mut cache = self.quote_cache.write();
        cache.retain(|entry| {
            entry.report_data != *report_data
                && entry.created.elapsed().as_secs() < QUOTE_CACHE_TTL_SECS
        });
        cache.push(QuoteCacheEntry {
            report_data: *report_data,
            evidence: evidence.clone(),
            created: Instant::now(),
        });
        while cache.len() > QUOTE_CACHE_MAX_ENTRIES {
            cache.remove(0);
        }
        drop(cache);

        info!(
            target: "neo::tee",
            "verified fresh SGX quote via operator quote service for per-request attestation"
        );

        Ok(evidence)
    }

    /// Bind a fresh quote to the enclave identity proven at initialization.
    ///
    /// DCAP already proved the quote is authentic; this additionally proves
    /// it describes the *same enclave* the runtime booted with, so a sidecar
    /// cannot satisfy requests with quotes for a different (possibly
    /// lower-security or debug) enclave.
    #[cfg(feature = "tee-sgx")]
    fn verify_fresh_quote_identity(
        init: &VerifiedSgxEvidence,
        fresh: &VerifiedSgxEvidence,
    ) -> TeeResult<()> {
        if fresh.mrenclave != init.mrenclave {
            return Err(TeeError::mrenclave_mismatch(
                &init.mrenclave,
                &fresh.mrenclave,
            ));
        }
        if fresh.mrsigner != init.mrsigner {
            return Err(TeeError::mrsigner_mismatch(&init.mrsigner, &fresh.mrsigner));
        }
        if fresh.isv_prod_id != init.isv_prod_id {
            return Err(TeeError::AttestationFailed(format!(
                "fresh SGX quote ISV product ID {} does not match initialized enclave {}",
                fresh.isv_prod_id, init.isv_prod_id
            )));
        }
        if fresh.isv_svn < init.isv_svn {
            return Err(TeeError::AttestationFailed(format!(
                "fresh SGX quote ISV SVN {} is below the initialized enclave SVN {}",
                fresh.isv_svn, init.isv_svn
            )));
        }
        Ok(())
    }

    #[cfg(feature = "tee-sgx")]
    fn cached_quote(&self, report_data: &[u8; 64]) -> Option<VerifiedSgxEvidence> {
        self.quote_cache
            .read()
            .iter()
            .find(|entry| {
                entry.report_data == *report_data
                    && entry.created.elapsed().as_secs() < QUOTE_CACHE_TTL_SECS
            })
            .map(|entry| entry.evidence.clone())
    }

    /// Increment and return the monotonic counter
    pub fn increment_counter(&self) -> TeeResult<u64> {
        if !self.is_ready() {
            return Err(TeeError::EnclaveNotInitialized);
        }

        let mut counter = self.monotonic_counter.write();
        *counter += 1;
        let value = *counter;

        // Persist counter to sealed storage
        self.save_monotonic_counter(value)?;

        Ok(value)
    }

    /// Get current monotonic counter value
    pub fn current_counter(&self) -> TeeResult<u64> {
        if !self.is_ready() {
            return Err(TeeError::EnclaveNotInitialized);
        }
        Ok(*self.monotonic_counter.read())
    }

    /// Shutdown the enclave
    pub fn shutdown(&self) -> TeeResult<()> {
        let mut state = self.state.write();
        if *state != EnclaveState::Ready {
            return Ok(());
        }

        *state = EnclaveState::ShuttingDown;
        info!("Shutting down TEE enclave");

        // Clear sensitive data (Zeroizing zeroes the key material on drop).
        *self.sealing_key.write() = None;
        #[cfg(feature = "tee-sgx")]
        {
            *self.sgx_evidence.write() = None;
            self.quote_cache.write().clear();
        }

        *state = EnclaveState::Uninitialized;
        info!("TEE enclave shutdown complete");
        Ok(())
    }

    /// Derive sealing key from hardware or simulation
    ///
    /// C-2: without `tee-sgx` the software derivation is only compiled for
    /// tests and the explicit `tee-sgx-sim` feature. A default (release) build
    /// therefore fails closed instead of silently sealing data with a key that
    /// any host process can recompute.
    fn derive_sealing_key(&self) -> TeeResult<[u8; 32]> {
        #[cfg(feature = "tee-sgx")]
        {
            self.derive_sgx_sealing_key()
        }

        #[cfg(all(not(feature = "tee-sgx"), any(test, feature = "tee-sgx-sim")))]
        {
            self.derive_simulated_sealing_key()
        }

        #[cfg(all(not(feature = "tee-sgx"), not(test), not(feature = "tee-sgx-sim")))]
        {
            Err(TeeError::FeatureNotEnabled(
                "enclave sealing key derivation unavailable: hardware sealing requires the \
                 `tee-sgx` feature (simulated sealing keys are not permitted in this build)"
                    .to_string(),
            ))
        }
    }

    /// Derive sealing key from SGX hardware
    #[cfg(feature = "tee-sgx")]
    fn derive_sgx_sealing_key(&self) -> TeeResult<[u8; 32]> {
        if !self.config.simulation {
            let material = crate::sgx::verify_runtime_evidence(
                &self.config.sealed_data_path,
                self.config.expected_mrenclave,
                self.config.expected_mrsigner,
                self.config.min_isv_svn,
                self.config.allow_debug_in_production,
            )?;
            let sealing_key = material.sealing_key;
            *self.sgx_evidence.write() = Some(material.evidence);
            return Ok(sealing_key);
        }

        // Keep deterministic fallback only for explicit simulation mode in tee-sgx builds.
        use neo_cryptography::Sha256Hasher;
        let machine_id = self.get_machine_identifier();
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"neo-tee-sgx-simulation-key-v2");
        hasher.update(machine_id);
        hasher.update(self.config.sealed_data_path.to_string_lossy().as_bytes());
        hasher.update((self.config.heap_size_mb as u64).to_le_bytes());
        hasher.update((self.config.tcs_count as u64).to_le_bytes());
        let sealing_key = hasher.finalize();
        debug!("using deterministic SGX simulation sealing key (simulation=true)");
        Ok(sealing_key)
    }

    /// Derive simulated sealing key for testing
    #[cfg(all(not(feature = "tee-sgx"), any(test, feature = "tee-sgx-sim")))]
    fn derive_simulated_sealing_key(&self) -> TeeResult<[u8; 32]> {
        use neo_cryptography::Sha256Hasher;

        // In simulation mode, derive the sealing key from a machine-specific identifier.
        // On SGX hardware, this value is derived via EGETKEY.
        let machine_id = self.get_machine_identifier();

        // Use HKDF-like two-step derivation for better security
        // Step 1: Extract PRK from machine_id
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"neo-tee-simulation-extract");
        hasher.update(machine_id);
        let prk = hasher.finalize();

        // Step 2: Expand to get final key
        let mut hasher = Sha256Hasher::new();
        hasher.update(prk);
        hasher.update(b"neo-tee-simulation-key-v2");
        hasher.update(self.config.sealed_data_path.to_string_lossy().as_bytes());
        hasher.update((self.config.heap_size_mb as u64).to_le_bytes());
        hasher.update((self.config.tcs_count as u64).to_le_bytes());
        let sealing_key = hasher.finalize();

        debug!("Derived simulated sealing key using HKDF-like derivation");
        Ok(sealing_key)
    }

    /// Get a machine-specific identifier for key derivation fallback paths.
    ///
    /// This is used in simulation mode and in SGX builds when code is not
    /// executing inside an enclave and must fail over to deterministic software
    /// key derivation.
    #[cfg(any(feature = "tee-sgx", test, feature = "tee-sgx-sim"))]
    fn get_machine_identifier(&self) -> Vec<u8> {
        use neo_cryptography::Sha256Hasher;

        let mut hasher = Sha256Hasher::new();

        // Combine various system identifiers
        if let Ok(hostname) = std::env::var("HOSTNAME") {
            hasher.update(hostname.as_bytes());
        }
        if let Ok(user) = std::env::var("USER") {
            hasher.update(user.as_bytes());
        }

        // Add some randomness on first run, persist it
        let id_file = self.config.sealed_data_path.join(".machine_id");
        let machine_id = if id_file.exists() {
            match std::fs::read(&id_file) {
                Ok(id) => {
                    if id.len() == 32 {
                        id
                    } else {
                        warn!("Invalid machine_id file size, generating new ID");
                        Self::generate_and_save_machine_id(&id_file)
                    }
                }
                Err(e) => {
                    warn!("Failed to read machine_id: {e}, generating new");
                    Self::generate_and_save_machine_id(&id_file)
                }
            }
        } else {
            Self::generate_and_save_machine_id(&id_file)
        };

        hasher.update(machine_id);
        hasher.finalize().to_vec()
    }

    /// Generate and save a new machine identifier
    #[cfg(any(feature = "tee-sgx", test, feature = "tee-sgx-sim"))]
    fn generate_and_save_machine_id(id_file: &Path) -> Vec<u8> {
        let id = neo_primitives::random::random_array::<32>();

        // Ensure parent directory exists
        if let Some(parent) = id_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        if let Err(e) = crate::fs_acl::write_owner_only(id_file, &id) {
            warn!("Failed to persist machine_id: {e}");
        }

        id.to_vec()
    }

    fn counter_file_path(&self) -> PathBuf {
        self.config.sealed_data_path.join(".monotonic_counter")
    }

    fn load_monotonic_counter(&self) -> TeeResult<()> {
        let path = self.counter_file_path();
        if path.exists() {
            let data = std::fs::read(&path)?;
            if data.len() >= 8 {
                let value = u64::from_le_bytes(data[..8].try_into().unwrap());
                *self.monotonic_counter.write() = value;
                debug!("Loaded monotonic counter: {value}");
            } else {
                return Err(TeeError::enclave_init_error(
                    EnclaveInitError::CounterLoadFailed,
                    "Counter file too short",
                ));
            }
        }
        Ok(())
    }

    /// Persist the counter through an atomic durable replace, then restrict the
    /// file to the owner. A crash mid-write leaves the previous complete value
    /// (or none on a torn first write), never a truncated file that would stop
    /// the next initialization.
    fn save_monotonic_counter(&self, value: u64) -> TeeResult<()> {
        let path = self.counter_file_path();
        neo_primitives::durable_fs::write_file_durable(&path, &value.to_le_bytes())?;
        crate::fs_acl::restrict_owner_only(&path)?;
        Ok(())
    }

    /// Verify MRENCLAVE against expected value
    pub fn verify_mrenclave(&self, actual_mrenclave: &[u8; 32]) -> TeeResult<()> {
        if let Some(expected) = self.config.expected_mrenclave {
            if &expected != actual_mrenclave {
                return Err(TeeError::mrenclave_mismatch(&expected, actual_mrenclave));
            }
            debug!("MRENCLAVE verification passed");
        }
        Ok(())
    }

    /// Verify MRSIGNER against expected value
    pub fn verify_mrsigner(&self, actual_mrsigner: &[u8; 32]) -> TeeResult<()> {
        if let Some(expected) = self.config.expected_mrsigner {
            if &expected != actual_mrsigner {
                return Err(TeeError::mrsigner_mismatch(&expected, actual_mrsigner));
            }
            debug!("MRSIGNER verification passed");
        }
        Ok(())
    }
}

impl Drop for TeeEnclave {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_enclave_lifecycle() {
        let temp = tempdir().unwrap();
        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: true,
            ..Default::default()
        };

        let enclave = TeeEnclave::new(config);
        assert_eq!(enclave.state(), EnclaveState::Uninitialized);

        let result = enclave.initialize().unwrap();
        assert_eq!(result.state, EnclaveState::Ready);
        assert!(result.sealing_key_derived);
        assert_eq!(enclave.state(), EnclaveState::Ready);
        assert!(enclave.is_ready());

        // Test monotonic counter
        let c1 = enclave.increment_counter().unwrap();
        let c2 = enclave.increment_counter().unwrap();
        assert_eq!(c2, c1 + 1);
        assert!(enclave.sealing_key().is_ok());

        enclave.shutdown().unwrap();
        assert_eq!(enclave.state(), EnclaveState::Uninitialized);
        assert!(enclave.sealing_key().is_err());
    }

    #[test]
    fn test_corrupt_monotonic_counter_fails_closed() {
        let temp = tempdir().unwrap();
        let counter_path = temp.path().join(".monotonic_counter");
        std::fs::write(&counter_path, [0u8; 4]).expect("write truncated counter");

        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: true,
            ..Default::default()
        };

        let enclave = TeeEnclave::new(config);
        let err = enclave
            .initialize()
            .expect_err("corrupt counter must fail closed");
        match err {
            TeeError::EnclaveInitError { error, .. } => {
                assert_eq!(error, EnclaveInitError::CounterLoadFailed);
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(!enclave.is_ready());
    }

    #[test]
    fn test_sealing_key_is_refused_after_failed_initialization() {
        let temp = tempdir().unwrap();
        let counter_path = temp.path().join(".monotonic_counter");
        std::fs::write(&counter_path, [0u8; 4]).expect("write truncated counter");

        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: true,
            ..Default::default()
        };
        let enclave = TeeEnclave::new(config);
        assert!(enclave.initialize().is_err());
        assert!(enclave.sealing_key().is_err());
    }

    #[test]
    fn test_counter_increment_is_durably_replaced() {
        let temp = tempdir().unwrap();
        let counter_path = temp.path().join(".monotonic_counter");
        std::fs::write(&counter_path, 7_u64.to_le_bytes()).expect("write prior counter");
        // A counter history needs its rollback floor witness.
        crate::enclave::rollback_floor::store(
            &crate::enclave::rollback_floor::floor_path(temp.path()),
            7,
        )
        .expect("prior floor");

        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: true,
            ..Default::default()
        };
        let enclave = TeeEnclave::new(config);
        enclave.initialize().unwrap();
        assert_eq!(enclave.increment_counter().unwrap(), 8);

        assert_eq!(std::fs::read(&counter_path).unwrap(), 8_u64.to_le_bytes());
        assert!(!temp.path().join(".monotonic_counter.tmp").exists());
    }

    #[test]
    fn test_double_initialization() {
        let temp = tempdir().unwrap();
        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: true,
            ..Default::default()
        };

        let enclave = TeeEnclave::new(config);
        enclave.initialize().unwrap();

        // Second initialization should fail
        let result = enclave.initialize();
        assert!(result.is_err());

        match result.unwrap_err() {
            TeeError::EnclaveInitError { error, .. } => {
                assert_eq!(error, EnclaveInitError::AlreadyInitialized);
            }
            _ => panic!("Expected AlreadyInitialized error"),
        }
    }

    #[test]
    fn test_invalid_configuration() {
        let temp = tempdir().unwrap();

        // Test invalid heap size
        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            heap_size_mb: 0,
            simulation: true,
            ..Default::default()
        };
        let enclave = TeeEnclave::new(config);
        let result = enclave.initialize();
        assert!(result.is_err());

        // Test invalid TCS count
        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            tcs_count: 0,
            simulation: true,
            ..Default::default()
        };
        let enclave = TeeEnclave::new(config);
        let result = enclave.initialize();
        assert!(result.is_err());
    }

    #[test]
    fn test_debug_mode_restriction() {
        let temp = tempdir().unwrap();

        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            debug_mode: true,
            simulation: false, // Production mode
            allow_debug_in_production: false,
            ..Default::default()
        };
        let enclave = TeeEnclave::new(config);
        let result = enclave.initialize();
        assert!(result.is_err());

        // Allow debug mode
        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            debug_mode: true,
            simulation: false,
            allow_debug_in_production: true,
            ..Default::default()
        };
        let enclave = TeeEnclave::new(config);
        // Will still fail in simulation mode without SGX device, but not due to debug restriction
        // Just check the error is NOT about debug mode
        let result = enclave.initialize();
        if let Err(e) = result {
            let msg = e.to_string();
            assert!(!msg.contains("Debug mode not allowed"));
        }
    }

    #[cfg(feature = "tee-sgx")]
    #[test]
    fn test_sgx_hardware_mode_fails_closed_without_verified_evidence() {
        let temp = tempdir().unwrap();
        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: false,
            ..Default::default()
        };

        let enclave = TeeEnclave::new(config);
        let err = enclave
            .initialize()
            .expect_err("hardware mode must fail closed without verified SGX quote evidence");

        match err {
            TeeError::EnclaveInitError { error, .. } => {
                assert_eq!(error, EnclaveInitError::HardwareUnavailable);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[cfg(feature = "tee-sgx")]
    #[test]
    fn test_sgx_hardware_mode_accepts_real_evidence_when_opted_in() {
        if std::env::var("NEO_TEE_RUN_REAL_SGX_TEST").as_deref() != Ok("1") {
            // Opt-in only: requires operator-provided real SGX quote + sealing key evidence.
            return;
        }

        let temp = tempdir().unwrap();
        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: false,
            ..Default::default()
        };

        let enclave = TeeEnclave::new(config);
        let init = enclave.initialize().expect(
            "real SGX test requires valid evidence (NEO_TEE_SGX_QUOTE_PATH + NEO_TEE_SGX_SEALING_KEY_PATH/HEX)",
        );
        assert!(init.hardware_attestation_available);
        assert!(enclave.is_ready());
    }

    #[test]
    fn test_mrenclave_verification() {
        let temp = tempdir().unwrap();
        let expected = [0x42u8; 32];

        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: true, // Simulation mode skips verification
            expected_mrenclave: Some(expected),
            ..Default::default()
        };

        let enclave = TeeEnclave::new(config);
        enclave.initialize().unwrap();

        // Correct MRENCLAVE should pass
        assert!(enclave.verify_mrenclave(&expected).is_ok());

        // Wrong MRENCLAVE should fail
        let wrong = [0x00u8; 32];
        let result = enclave.verify_mrenclave(&wrong);
        assert!(result.is_err());
        match result.unwrap_err() {
            TeeError::MrEnclaveMismatch { .. } => {}
            _ => panic!("Expected MrEnclaveMismatch error"),
        }
    }

    #[test]
    fn test_mrsigner_verification() {
        let temp = tempdir().unwrap();
        let expected = [0x42u8; 32];

        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: true,
            expected_mrsigner: Some(expected),
            ..Default::default()
        };

        let enclave = TeeEnclave::new(config);
        enclave.initialize().unwrap();

        // Correct MRSIGNER should pass
        assert!(enclave.verify_mrsigner(&expected).is_ok());

        // Wrong MRSIGNER should fail
        let wrong = [0x00u8; 32];
        let result = enclave.verify_mrsigner(&wrong);
        assert!(result.is_err());
        match result.unwrap_err() {
            TeeError::MrSignerMismatch { .. } => {}
            _ => panic!("Expected MrSignerMismatch error"),
        }
    }

    #[test]
    fn test_operations_before_init() {
        let temp = tempdir().unwrap();
        let config = EnclaveConfig {
            sealed_data_path: temp.path().to_path_buf(),
            simulation: true,
            ..Default::default()
        };

        let enclave = TeeEnclave::new(config);

        // Operations should fail before initialization
        assert!(enclave.increment_counter().is_err());
        assert!(enclave.current_counter().is_err());
    }

    #[test]
    fn test_config_validation() {
        // Valid config
        let config = EnclaveConfig {
            heap_size_mb: 256,
            tcs_count: 4,
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        // Invalid heap size (too large)
        let config = EnclaveConfig {
            heap_size_mb: 5000,
            ..Default::default()
        };
        assert!(config.validate().is_err());

        // Invalid TCS count
        let config = EnclaveConfig {
            tcs_count: 300,
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }
}
