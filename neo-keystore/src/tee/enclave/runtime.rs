//! Enclave runtime implementation

use crate::tee::error::{EnclaveInitError, TeeError, TeeResult};
#[cfg(feature = "tee-sgx")]
use crate::tee::sgx::VerifiedSgxEvidence;
#[cfg(feature = "tee-sgx")]
use crate::tee::sgx_quote_service::{self, QuoteServiceConfig};
use parking_lot::RwLock;
#[cfg(any(feature = "tee-sgx", test, feature = "tee-sgx-sim"))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(feature = "tee-sgx")]
use std::time::Instant;
use tracing::{debug, error, info, warn};

mod config;
#[cfg(test)]
mod tests;

pub use config::{EnclaveConfig, EnclaveState, InitResult};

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
    /// Serializes external rollback-floor updates so concurrent threads cannot regress the floor.
    floor_lock: parking_lot::Mutex<()>,
    /// Initialization error details (if any)
    init_error: RwLock<Option<String>>,
    /// Optional caller-supplied [`TeeProvider`] (e.g. TDX/SEV-SNP/Nitro with a
    /// configured root-of-trust [`ChainVerifier`]).
    custom_provider: Option<std::sync::Arc<dyn crate::tee::providers::TeeProvider>>,
    /// Hardware-verified attestation measurement binding the active ephemeral
    /// CVM session key (when `allow_ephemeral_cvm_key` was opted in).
    cvm_binding_measurement: RwLock<Option<crate::tee::providers::TeeMeasurement>>,
    /// Verified SGX quote evidence (strict hardware mode only).
    #[cfg(feature = "tee-sgx")]
    sgx_evidence: RwLock<Option<VerifiedSgxEvidence>>,
    /// Verified per-request quotes from the operator quote service
    /// (strict hardware mode only).
    #[cfg(feature = "tee-sgx")]
    quote_cache: RwLock<Vec<QuoteCacheEntry>>,
}

impl std::fmt::Debug for TeeEnclave {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeeEnclave")
            .field("config", &self.config)
            .field("state", &*self.state.read())
            .field("has_sealing_key", &self.sealing_key.read().is_some())
            .field("monotonic_counter", &*self.monotonic_counter.read())
            .finish_non_exhaustive()
    }
}

impl TeeEnclave {
    /// Create a new TEE enclave with the given configuration
    pub fn new(config: EnclaveConfig) -> Self {
        Self {
            config,
            state: RwLock::new(EnclaveState::Uninitialized),
            sealing_key: RwLock::new(None),
            monotonic_counter: RwLock::new(0),
            floor_lock: parking_lot::Mutex::new(()),
            init_error: RwLock::new(None),
            custom_provider: None,
            cvm_binding_measurement: RwLock::new(None),
            #[cfg(feature = "tee-sgx")]
            sgx_evidence: RwLock::new(None),
            #[cfg(feature = "tee-sgx")]
            quote_cache: RwLock::new(Vec::new()),
        }
    }

    /// Creates a new TEE enclave wired to an explicit [`TeeProvider`] (for
    /// example `IntelTdxProvider::new().with_chain_verifier(...)`).
    pub fn new_with_provider(
        config: EnclaveConfig,
        provider: std::sync::Arc<dyn crate::tee::providers::TeeProvider>,
    ) -> Self {
        let mut enclave = Self::new(config);
        enclave.custom_provider = Some(provider);
        enclave
    }

    /// Returns the verified CVM attestation measurement bound to the active
    /// ephemeral session key, if one was initialized.
    pub fn cvm_attestation_measurement(&self) -> Option<crate::tee::providers::TeeMeasurement> {
        self.cvm_binding_measurement.read().clone()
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
        let floor_path =
            crate::tee::enclave::rollback_floor::floor_path(&self.config.sealed_data_path);
        match crate::tee::enclave::rollback_floor::load(&floor_path) {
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
                crate::tee::enclave::rollback_floor::store(&floor_path, 0).map_err(|e| {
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
            if let Err(e) = crate::tee::fs_acl::restrict_owner_only(path) {
                warn!("Failed to set directory permissions: {e}");
            }

            return Ok(());
        }

        // Create directory with restricted permissions
        match std::fs::create_dir_all(path) {
            Ok(()) => {
                if let Err(e) = crate::tee::fs_acl::restrict_owner_only(path) {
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
        if self.cvm_binding_measurement.read().is_some() {
            return true;
        }
        if self.config.backend != crate::tee::providers::TeeBackend::IntelSgx {
            return false;
        }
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

    /// Returns the configured custom provider, if any.
    pub fn custom_provider(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::tee::providers::TeeProvider>> {
        self.custom_provider.clone()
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

        let evidence = crate::tee::sgx::verify_quote_evidence(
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

    /// Raises the external rollback floor witness under `self.floor_lock`.
    pub(crate) fn raise_rollback_floor(&self, counter: u64) -> TeeResult<()> {
        let _guard = self.floor_lock.lock();
        super::rollback_floor::raise_to_cover(self.config.sealed_data_path.as_path(), counter)
    }

    /// Increment the monotonic counter, seal `plaintext` with `aad` and `context`,
    /// and advance the external rollback floor witness so a subsequent rollback
    /// fails closed on unseal.
    pub fn seal_with_rollback_floor(
        &self,
        plaintext: &[u8],
        aad: &[u8],
        context: &str,
    ) -> TeeResult<super::SealedData> {
        let counter = self.increment_counter()?;
        let sealing_key = self.sealing_key()?;
        let sealed = super::seal_data_with_context(plaintext, &sealing_key, aad, counter, context)?;
        self.raise_rollback_floor(counter)?;
        Ok(sealed)
    }

    /// Verify `expected_context`, `expected_aad`, and the external rollback floor
    /// witness before unsealing `sealed` with the enclave sealing key.
    pub fn unseal_with_rollback_floor(
        &self,
        sealed: &super::SealedData,
        expected_context: &str,
        expected_aad: &[u8],
        blob_kind: &str,
        missing_detail: &str,
        verb: &str,
    ) -> TeeResult<zeroize::Zeroizing<Vec<u8>>> {
        if sealed.context.as_deref() != Some(expected_context) {
            return Err(TeeError::UnsealingFailed(format!(
                "{blob_kind} context mismatch"
            )));
        }
        if sealed.aad != expected_aad {
            return Err(TeeError::UnsealingFailed(format!(
                "{blob_kind} AAD does not match expected value"
            )));
        }
        super::rollback_floor::enforce_blob_counter(
            self,
            sealed.counter,
            blob_kind,
            missing_detail,
            verb,
        )?;
        let sealing_key = self.sealing_key()?;
        Ok(zeroize::Zeroizing::new(super::unseal_data(
            sealed,
            &sealing_key,
            Some(sealed.counter),
        )?))
    }

    /// Sign a 32-byte `digest` using a deterministic secp256r1 key derived from
    /// the enclave sealing key and `domain`, without exposing either key outside
    /// the enclave wrapper.
    pub fn sign_domain_secp256r1(
        &self,
        domain: &[u8],
        digest: &[u8; 32],
    ) -> TeeResult<(Vec<u8>, Vec<u8>)> {
        use neo_cryptography::{Secp256r1Crypto, Sha256Hasher};
        let sealing_key = self.sealing_key()?;
        let mut derived = None;
        for counter in 0u8..=u8::MAX {
            let mut hasher = Sha256Hasher::new();
            hasher.update(domain);
            hasher.update(sealing_key.as_ref());
            hasher.update([counter]);
            let candidate = zeroize::Zeroizing::new(hasher.finalize());
            if let Ok(public_key) = Secp256r1Crypto::derive_public_key(&candidate) {
                derived = Some((candidate, public_key));
                break;
            }
        }
        let (private_key, public_key) = derived.ok_or_else(|| {
            TeeError::KeyDerivationFailed(
                "sealing key produced no valid secp256r1 key pair after 256 attempts".to_string(),
            )
        })?;
        let signature = Secp256r1Crypto::sign_prehash(digest, &private_key)
            .map_err(|e| TeeError::Other(format!("Failed to sign proof: {e}")))?;
        Ok((public_key, signature.to_vec()))
    }

    /// Increment and return the monotonic counter
    pub fn increment_counter(&self) -> TeeResult<u64> {
        if !self.is_ready() {
            return Err(TeeError::EnclaveNotInitialized);
        }

        let mut counter = self.monotonic_counter.write();
        let value = counter
            .checked_add(1)
            .ok_or_else(|| TeeError::Other("monotonic counter overflow".to_string()))?;

        // Persist counter to sealed storage before updating in-memory state.
        self.save_monotonic_counter(value)?;
        *counter = value;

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

    /// Derive sealing key from hardware, explicit software TEE backend, or simulation.
    ///
    /// C-2: for the default `IntelSgx` backend without `tee-sgx`, the software
    /// simulation derivation is only compiled for tests and the explicit
    /// `tee-sgx-sim` feature. A default (release) build therefore fails closed
    /// instead of silently sealing data with a key that any host process can
    /// recompute. Callers that deliberately want OS-hardened software-only
    /// sealing (with zero hardware isolation claims) must explicitly select
    /// [`crate::tee::providers::TeeBackend::Software`].
    fn derive_sealing_key(&self) -> TeeResult<[u8; 32]> {
        use crate::tee::providers::{TeeBackend, TeeProvider, TeeProviderRegistry};

        if self.config.backend == TeeBackend::Software && self.custom_provider.is_none() {
            warn!(
                target: "neo::tee",
                "deriving sealing key via explicit Software TEE backend \
                 (OS-hardened CSPRNG + mlock/VirtualLock + HKDF-SHA256; NO hardware isolation)"
            );
            let provider = crate::tee::providers::SoftwareTeeProvider::new();
            let key = provider.derive_sealing_key(&self.config.sealed_data_path)?;
            return Ok(*key);
        }

        if self.config.backend != TeeBackend::IntelSgx {
            let provider: std::sync::Arc<dyn TeeProvider> =
                if let Some(ref custom) = self.custom_provider {
                    std::sync::Arc::clone(custom)
                } else {
                    let registry = TeeProviderRegistry::with_builtins();
                    registry.get(self.config.backend).ok_or_else(|| {
                        TeeError::FeatureNotEnabled(format!(
                            "TEE backend '{}' is not registered",
                            self.config.backend
                        ))
                    })?
                };
            if self.config.allow_ephemeral_cvm_key
                && matches!(
                    self.config.backend,
                    TeeBackend::IntelTdx
                        | TeeBackend::AmdSevSnp
                        | TeeBackend::AwsNitro
                        | TeeBackend::AzureConfidential
                        | TeeBackend::GcpConfidential
                        | TeeBackend::ArmCca
                )
            {
                let binding = provider.init_ephemeral_session_key()?;
                warn!(
                    target: "neo::tee",
                    backend = %self.config.backend,
                    "initialized volatile ephemeral CVM session key bound into verified hardware \
                     quote report_data (in-memory only; lost on restart)"
                );
                *self.cvm_binding_measurement.write() = Some(binding.measurement);
                return Ok(*binding.key);
            }
            let key = provider.derive_sealing_key(&self.config.sealed_data_path)?;
            return Ok(*key);
        }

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
            let material = crate::tee::sgx::verify_runtime_evidence(
                &self.config.sealed_data_path,
                self.config.expected_mrenclave,
                self.config.expected_mrsigner,
                self.config.min_isv_svn,
                self.config.allow_debug_in_production,
            )?;
            let sealing_key = *material.sealing_key;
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

        if let Err(e) = crate::tee::fs_acl::write_owner_only(id_file, &id) {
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
        crate::tee::fs_acl::restrict_owner_only(&path)?;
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
