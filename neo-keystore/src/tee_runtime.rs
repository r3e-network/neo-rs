//! TEE runtime assembly (privacy-mode encryption + enclave/mempool wiring).
//!
//! Phase 3 S6c: sank from neo-node's `tee_integration` module. The RPC-facing
//! `PrivacySubmitter` adapter stays in the assembly layer so this crate remains
//! rpc-free. Gated behind the `integration` feature (default on since Phase 9,
//! F14), which also activates the wallet/protocol/contract edges it needs.

use crate::tee::{
    attestation::AttestationService,
    enclave::{EnclaveConfig, TeeEnclave},
    wallet::TeeWalletProvider,
};
use crate::tee_mempool::{
    CommitteeEpochKey, FairOrderingPolicy, KeyEncapsulation, MlKem768KemKey, TeeMempool,
    TeeMempoolConfig,
};
use neo_cryptography::Hex;
use parking_lot::RwLock;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use tracing::{info, warn};

/// Name of the wallet the startup self-check creates inside the sealed data path.
const STARTUP_SELF_CHECK_WALLET: &str = "neo-node-tee-startup-self-check";

/// Environment variables pinning the enclave identity accepted in strict SGX mode.
const ENV_SGX_EXPECTED_MRENCLAVE: &str = "NEO_TEE_SGX_EXPECTED_MRENCLAVE";
const ENV_SGX_EXPECTED_MRSIGNER: &str = "NEO_TEE_SGX_EXPECTED_MRSIGNER";
const ENV_SGX_MIN_ISV_SVN: &str = "NEO_TEE_SGX_MIN_ISV_SVN";

/// Operator pins for the enclave identity verified in strict SGX mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SgxIdentityPins {
    mrenclave: Option<[u8; 32]>,
    mrsigner: Option<[u8; 32]>,
    min_isv_svn: u16,
}

impl SgxIdentityPins {
    fn is_pinned(&self) -> bool {
        self.mrenclave.is_some() || self.mrsigner.is_some() || self.min_isv_svn > 1
    }
}

/// Reads the SGX identity pins through `read` (absent variables yield `None`).
///
/// Without a pin, strict mode accepts any enclave whose DCAP-verified quote
/// binds the sealing key. A pin narrows that to one enclave build (`MRENCLAVE`),
/// one signer (`MRSIGNER`) or a minimum security version. Invalid values fail
/// closed: a pin that cannot be enforced must never be dropped silently.
fn pinned_sgx_identity(
    read: impl Fn(&str) -> Option<String>,
) -> crate::tee::TeeResult<SgxIdentityPins> {
    let invalid = |name: &str, detail: &str| {
        crate::tee::TeeError::enclave_init_error(
            crate::tee::EnclaveInitError::InvalidConfiguration,
            format!("{name} {detail}"),
        )
    };
    let hash = |name: &str| -> crate::tee::TeeResult<Option<[u8; 32]>> {
        let Some(value) = read(name) else {
            return Ok(None);
        };
        let bytes: [u8; 32] = Hex::try_decode(value.trim())
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| invalid(name, "must be exactly 32 bytes (64 hex chars)"))?;
        Ok(Some(bytes))
    };
    let min_isv_svn = match read(ENV_SGX_MIN_ISV_SVN) {
        None => 1,
        Some(value) => value
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|svn| *svn >= 1)
            .ok_or_else(|| {
                invalid(
                    ENV_SGX_MIN_ISV_SVN,
                    "must be a decimal security version of at least 1",
                )
            })?,
    };
    Ok(SgxIdentityPins {
        mrenclave: hash(ENV_SGX_EXPECTED_MRENCLAVE)?,
        mrsigner: hash(ENV_SGX_EXPECTED_MRSIGNER)?,
        min_isv_svn,
    })
}

/// Resolved privacy-mode encryption configuration (strictly opt-in).
///
/// Produced from the `[privacy]` config section; `None` everywhere else means
/// privacy mode is off and the pre-privacy behavior is kept byte-for-byte.
#[derive(Clone)]
pub enum PrivacyEncryption {
    /// Committee epoch key material explicitly provisioned via config.
    CommitteeKey {
        /// Keyper committee epoch identifier.
        epoch_id: u64,
        /// 32-byte committee epoch encryption secret.
        secret: zeroize::Zeroizing<[u8; 32]>,
    },
    /// Enclave sealing key encapsulates payload keys (rollback-floor guarded).
    TeeSealedKey,
    /// Post-quantum `ML-KEM-768` (NIST FIPS 203) public-key encapsulation.
    MlKem768 {
        /// Key epoch identifier.
        epoch_id: u64,
    },
}

/// C-7: hand-written `Debug` that never prints the committee epoch secret.
/// This enum is logged (e.g. `mode = ?mode`) and may end up in diagnostics,
/// so deriving `Debug` would leak the content-encryption key.
impl std::fmt::Debug for PrivacyEncryption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CommitteeKey { epoch_id, .. } => f
                .debug_struct("CommitteeKey")
                .field("epoch_id", epoch_id)
                .field("secret", &"[REDACTED]")
                .finish(),
            Self::TeeSealedKey => f.write_str("TeeSealedKey"),
            Self::MlKem768 { epoch_id } => f
                .debug_struct("MlKem768")
                .field("epoch_id", epoch_id)
                .finish(),
        }
    }
}

/// Operator environment overrides supplied by the host binary (`neo-node`).
#[derive(Debug, Clone, Default)]
pub struct TeeRuntimeEnv {
    /// Override backend name (`NEO_TEE_BACKEND`).
    pub backend: Option<String>,
    /// Allow SGX simulation in release builds (`NEO_TEE_ALLOW_SIMULATION`).
    pub allow_simulation: bool,
    /// Expected SGX MRENCLAVE hex pin (`NEO_TEE_SGX_EXPECTED_MRENCLAVE`).
    pub expected_mrenclave: Option<String>,
    /// Expected SGX MRSIGNER hex pin (`NEO_TEE_SGX_EXPECTED_MRSIGNER`).
    pub expected_mrsigner: Option<String>,
    /// Minimum SGX ISV SVN (`NEO_TEE_SGX_MIN_ISV_SVN`).
    pub min_isv_svn: Option<String>,
    /// Allow ephemeral CVM session key fallback (`NEO_TEE_ALLOW_EPHEMERAL_CVM_KEY`).
    pub allow_ephemeral_cvm_key: bool,
    /// Optional DER-encoded vendor root CA path for hardware chain verification
    /// (`NEO_TEE_ROOT_CA_DER`).
    pub root_ca_der_path: Option<PathBuf>,
    /// Optional DER-encoded AMD ASK intermediate certificate path
    /// (`NEO_TEE_AMD_ASK_DER`).
    pub amd_ask_der_path: Option<PathBuf>,
    /// Optional DER-encoded AMD VCEK leaf certificate path
    /// (`NEO_TEE_AMD_VCEK_DER`).
    pub amd_vcek_der_path: Option<PathBuf>,
}

impl TeeRuntimeEnv {
    fn get(&self, name: &str) -> Option<String> {
        match name {
            ENV_SGX_EXPECTED_MRENCLAVE => self.expected_mrenclave.clone(),
            ENV_SGX_EXPECTED_MRSIGNER => self.expected_mrsigner.clone(),
            ENV_SGX_MIN_ISV_SVN => self.min_isv_svn.clone(),
            _ => None,
        }
    }
}

const ML_KEM_768_SEAL_CONTEXT: &str = "ml-kem-768-intake-seed";
const ML_KEM_768_SEED_FILE: &str = "ml_kem_768_seed.sealed";

/// Loads a hardware-sealed `ML-KEM-768` intake keypair for `epoch_id` from
/// `data_path`, or generates, seals, and atomically persists a new one when
/// absent or when `epoch_id` rotates.
fn load_or_create_sealed_ml_kem_768(
    enclave: &Arc<TeeEnclave>,
    data_path: &Path,
    epoch_id: u64,
) -> Result<MlKem768KemKey, crate::tee::TeeError> {
    let seed_path = data_path.join(ML_KEM_768_SEED_FILE);
    let expected_aad = epoch_id.to_le_bytes();
    if seed_path.exists() {
        let raw = std::fs::read(&seed_path)?;
        let sealed = crate::tee::enclave::SealedData::from_bytes(&raw)?;
        if sealed.aad == expected_aad {
            let unsealed = enclave.unseal_with_rollback_floor(
                &sealed,
                ML_KEM_768_SEAL_CONTEXT,
                &expected_aad,
                "ML-KEM-768 intake seed",
                "",
                "load",
            )?;
            let seed: [u8; neo_cryptography::pqc::ML_KEM_768_SEED_LEN] =
                unsealed.as_slice().try_into().map_err(|_| {
                    crate::tee::TeeError::UnsealingFailed(
                        "sealed ML-KEM-768 seed has unexpected length".to_string(),
                    )
                })?;
            return MlKem768KemKey::from_seed(epoch_id, seed);
        }
        info!(
            target: "neo::tee",
            epoch_id,
            "ML-KEM-768 epoch rotated; generating and sealing a new keypair"
        );
    }

    let key = MlKem768KemKey::generate(epoch_id)?;
    let seed = key.seed();
    let sealed =
        enclave.seal_with_rollback_floor(&*seed, &expected_aad, ML_KEM_768_SEAL_CONTEXT)?;
    let bytes = sealed.to_bytes()?;
    let tmp_path = data_path.join(format!("{ML_KEM_768_SEED_FILE}.tmp"));
    std::fs::write(&tmp_path, &bytes)?;
    std::fs::rename(&tmp_path, &seed_path)?;
    Ok(key)
}

impl PrivacyEncryption {
    /// Resolves `[privacy]` config values into an encryption mode.
    ///
    /// Fails closed on unknown modes or missing/invalid key material so that
    /// startup names exactly what is missing.
    pub fn resolve(
        encryption_mode: &str,
        committee_epoch_key_hex: Option<&str>,
        committee_epoch_id: Option<u64>,
        allow_plaintext: bool,
    ) -> Result<Self, String> {
        match encryption_mode {
            "committee_key" => {
                if !cfg!(debug_assertions) && !allow_plaintext {
                    return Err(
                        "privacy: plaintext committee_epoch_key_hex in TOML is refused in release \
                         builds; deliver epoch keys in RAM via tee::epoch_grant::EpochKeyGrant \
                         (or set NEO_TEE_ALLOW_PLAINTEXT_EPOCH_KEY=1 explicitly for lab testing)"
                            .to_string(),
                    );
                }
                if committee_epoch_key_hex.is_some() {
                    warn!(
                        target: "neo::tee",
                        "using plaintext committee_epoch_key_hex from config (prefer EpochKeyGrant for production TEEs)"
                    );
                }
                let hex_text = committee_epoch_key_hex.map(str::trim).ok_or_else(|| {
                    "privacy: encryption_mode = \"committee_key\" requires \
                         committee_epoch_key_hex (64 hex chars)"
                        .to_string()
                })?;
                let bytes = Hex::try_decode(hex_text).map_err(|err| {
                    format!("privacy: committee_epoch_key_hex is not valid hex: {err}")
                })?;
                let secret: [u8; 32] = bytes.try_into().map_err(|bytes: Vec<u8>| {
                    format!(
                        "privacy: committee_epoch_key_hex must be exactly 32 bytes \
                         (64 hex chars), got {} bytes",
                        bytes.len()
                    )
                })?;
                Ok(Self::CommitteeKey {
                    epoch_id: committee_epoch_id.unwrap_or(1),
                    secret: zeroize::Zeroizing::new(secret),
                })
            }
            "tee_sealed_key" => Ok(Self::TeeSealedKey),
            "ml_kem_768" => Ok(Self::MlKem768 {
                epoch_id: committee_epoch_id.unwrap_or(1),
            }),
            other => Err(format!(
                "privacy: unknown encryption_mode \"{other}\" \
                 (expected \"ml_kem_768\", \"committee_key\", or \"tee_sealed_key\")"
            )),
        }
    }
}

/// TEE runtime state
pub struct TeeRuntime {
    /// Shared TEE enclave handle.
    pub enclave: Arc<TeeEnclave>,
    /// Wallet provider backed by the enclave.
    pub wallet_provider: TeeWalletProvider,
    /// Privacy-enabled confidential mempool.
    pub mempool: TeeMempool,
    /// Attestation report verifier and issuer.
    pub attestation: AttestationService,
    /// Resolved privacy-mode configuration; `None` keeps pre-privacy behavior.
    privacy: Option<PrivacyEncryption>,
    /// Client-facing key encapsulation used by the encrypted submission RPC
    /// endpoint. Present only when privacy mode is enabled.
    intake_kem: Option<Arc<KeyEncapsulation>>,
}

impl std::fmt::Debug for TeeRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeeRuntime")
            .field("enclave", &self.enclave)
            .field("privacy", &self.privacy)
            .finish_non_exhaustive()
    }
}

fn active_runtime_slot() -> &'static RwLock<Option<Weak<TeeRuntime>>> {
    static ACTIVE_RUNTIME: OnceLock<RwLock<Option<Weak<TeeRuntime>>>> = OnceLock::new();
    ACTIVE_RUNTIME.get_or_init(|| RwLock::new(None))
}

/// Registers the active TEE runtime for cross-module consumers (for example,
/// consensus transaction proposal ordering).
pub fn register_active_runtime(runtime: &Arc<TeeRuntime>) {
    *active_runtime_slot().write() = Some(Arc::downgrade(runtime));
}

/// Clears the active TEE runtime registration.
pub fn clear_active_runtime() {
    *active_runtime_slot().write() = None;
}

/// Returns the active TEE runtime if one is currently registered and alive.
pub fn active_runtime() -> Option<Arc<TeeRuntime>> {
    let mut guard = active_runtime_slot().write();
    if let Some(weak) = guard.as_ref() {
        if let Some(runtime) = weak.upgrade() {
            return Some(runtime);
        }
        *guard = None;
    }
    None
}

impl TeeRuntime {
    /// Initialize the TEE runtime with the pre-privacy (plaintext mirroring)
    /// behavior and default (strict) environment overrides.
    pub fn new(
        data_path: PathBuf,
        ordering_policy: &str,
        mempool_capacity: usize,
    ) -> Result<Self, crate::tee::TeeError> {
        Self::build(
            data_path,
            ordering_policy,
            mempool_capacity,
            None,
            &TeeRuntimeEnv::default(),
        )
    }

    /// Initialize the TEE runtime with explicit host-supplied environment overrides.
    pub fn new_with_env(
        data_path: PathBuf,
        ordering_policy: &str,
        mempool_capacity: usize,
        env: &TeeRuntimeEnv,
    ) -> Result<Self, crate::tee::TeeError> {
        Self::build(data_path, ordering_policy, mempool_capacity, None, env)
    }

    /// Initialize the TEE runtime with privacy mode explicitly enabled and
    /// default (strict) environment overrides.
    pub fn with_privacy(
        data_path: PathBuf,
        ordering_policy: &str,
        mempool_capacity: usize,
        privacy: PrivacyEncryption,
    ) -> Result<Self, crate::tee::TeeError> {
        Self::build(
            data_path,
            ordering_policy,
            mempool_capacity,
            Some(&privacy),
            &TeeRuntimeEnv::default(),
        )
    }

    /// Initialize the TEE runtime with privacy mode and explicit host overrides.
    pub fn with_privacy_and_env(
        data_path: PathBuf,
        ordering_policy: &str,
        mempool_capacity: usize,
        privacy: PrivacyEncryption,
        env: &TeeRuntimeEnv,
    ) -> Result<Self, crate::tee::TeeError> {
        Self::build(
            data_path,
            ordering_policy,
            mempool_capacity,
            Some(&privacy),
            env,
        )
    }

    fn build(
        data_path: PathBuf,
        ordering_policy: &str,
        mempool_capacity: usize,
        privacy: Option<&PrivacyEncryption>,
        env: &TeeRuntimeEnv,
    ) -> Result<Self, crate::tee::TeeError> {
        info!(target: "neo::tee", "Initializing TEE runtime");

        // Create enclave configuration
        let backend = match env.backend.as_deref() {
            Some(raw) => raw.parse::<crate::tee::TeeBackend>().map_err(|msg| {
                crate::tee::TeeError::enclave_init_error(
                    crate::tee::EnclaveInitError::InvalidConfiguration,
                    format!("invalid NEO_TEE_BACKEND: {msg}"),
                )
            })?,
            None => crate::tee::TeeBackend::IntelSgx,
        };
        let allow_simulation = env.allow_simulation;
        let simulation = backend == crate::tee::TeeBackend::IntelSgx && !cfg!(feature = "tee-sgx");
        if simulation && !cfg!(debug_assertions) && !allow_simulation {
            return Err(crate::tee::TeeError::enclave_init_error(
                crate::tee::EnclaveInitError::InvalidConfiguration,
                "TEE simulation mode is not allowed in release builds without NEO_TEE_ALLOW_SIMULATION=1",
            ));
        }

        let pins = pinned_sgx_identity(|name| env.get(name))?;
        if pins.is_pinned() && (simulation || backend != crate::tee::TeeBackend::IntelSgx) {
            return Err(crate::tee::TeeError::enclave_init_error(
                crate::tee::EnclaveInitError::InvalidConfiguration,
                "SGX identity pins (NEO_TEE_SGX_EXPECTED_MRENCLAVE, NEO_TEE_SGX_EXPECTED_MRSIGNER, \
                 NEO_TEE_SGX_MIN_ISV_SVN) cannot be enforced by a simulated or non-SGX backend; \
                 refusing to initialize without enforcing them",
            ));
        }

        let allow_ephemeral_cvm_key = env.allow_ephemeral_cvm_key;

        let enclave_config = EnclaveConfig {
            backend,
            sealed_data_path: data_path.clone(),
            debug_mode: cfg!(debug_assertions),
            heap_size_mb: 256,
            tcs_count: 4,
            simulation,
            allow_debug_in_production: cfg!(debug_assertions),
            expected_mrenclave: pins.mrenclave,
            expected_mrsigner: pins.mrsigner,
            min_isv_svn: pins.min_isv_svn,
            allow_ephemeral_cvm_key,
        };

        // Initialize enclave (wiring pure-Rust ChainVerifier when vendor root CA is provided)
        let custom_provider = build_verified_tee_provider(backend, env)?;
        let enclave = Arc::new(match custom_provider {
            Some(provider) => TeeEnclave::new_with_provider(enclave_config, provider),
            None => TeeEnclave::new(enclave_config),
        });
        enclave.initialize()?;

        // Log enclave mode
        if backend == crate::tee::TeeBackend::Software {
            warn!(target: "neo::tee", "TEE enclave initialized in SOFTWARE mode (OS-hardened; NO hardware isolation)");
        } else if backend == crate::tee::TeeBackend::IntelSgx && cfg!(feature = "tee-sgx") {
            info!(target: "neo::tee", "TEE enclave initialized in SGX hardware mode");
        } else if backend == crate::tee::TeeBackend::IntelSgx {
            warn!(target: "neo::tee", "TEE enclave initialized in SIMULATION mode (not secure for production)");
        } else {
            info!(target: "neo::tee", backend = %backend, "TEE enclave initialized");
        }

        // Parse ordering policy
        let policy = parse_ordering_policy(ordering_policy);
        info!(target: "neo::tee", policy = ?policy, "Using fair ordering policy");

        // Create TEE mempool.
        //
        // Privacy-off path is byte-identical to the pre-privacy construction
        // (`encrypt_contents: false`, `TeeMempool::new`). Privacy-on paths
        // enable content encryption:
        // - `tee_sealed_key`: the enclave sealing key encapsulates payload keys.
        // - `committee_key`: neo-tee provisions a fresh random epoch key per
        //   start (restart = new epoch) for the mempool-internal mirror; the
        //   client-facing intake KEM below uses the explicitly configured
        //   `committee_epoch_key_hex` secret.
        let mempool_config = TeeMempoolConfig {
            capacity: mempool_capacity,
            ordering_policy: policy,
            batch_interval: Duration::from_millis(100),
            encrypt_contents: privacy.is_some(),
        };
        // Client-facing intake KEM shared with the TEE mempool so submitted
        // encrypted envelopes and deferred `resolve_pending` use the same key.
        let intake_kem = match privacy {
            Some(PrivacyEncryption::CommitteeKey { epoch_id, secret }) => Some(Arc::new(
                KeyEncapsulation::CommitteeKey(CommitteeEpochKey::from_secret(*epoch_id, **secret)),
            )),
            Some(PrivacyEncryption::TeeSealedKey) => {
                Some(Arc::new(KeyEncapsulation::TeeSealed(enclave.clone())))
            }
            Some(PrivacyEncryption::MlKem768 { epoch_id }) => {
                let key = load_or_create_sealed_ml_kem_768(&enclave, &data_path, *epoch_id)?;
                Some(Arc::new(KeyEncapsulation::MlKem768(key)))
            }
            None => None,
        };
        let mempool = match &intake_kem {
            Some(kem) => TeeMempool::with_kem(enclave.clone(), mempool_config, Arc::clone(kem))?,
            None => TeeMempool::new(enclave.clone(), mempool_config)?,
        };

        // Create wallet provider
        let wallet_provider = TeeWalletProvider::new(enclave.clone())?;

        // Create attestation service
        let attestation = AttestationService::new(enclave.clone())?;

        if let Some(mode) = privacy {
            info!(
                target: "neo::tee",
                mode = ?mode,
                "TEE runtime initialized with privacy mode ENABLED (encrypted mempool contents)"
            );
        } else {
            info!(target: "neo::tee", "TEE runtime initialized successfully");
        }

        Ok(Self {
            enclave,
            wallet_provider,
            mempool,
            attestation,
            privacy: privacy.cloned(),
            intake_kem,
        })
    }

    /// Whether privacy mode is explicitly enabled on this runtime.
    pub fn privacy_enabled(&self) -> bool {
        self.privacy.is_some()
    }

    /// Active TEE backend selected at initialization.
    pub fn backend(&self) -> crate::tee::TeeBackend {
        self.enclave.config().backend
    }

    /// Whether the enclave is hardware-attested: a hardware-backed backend
    /// (`TeeBackend::is_hardware()`) that is neither simulated nor a debug
    /// enclave. A pure-software backend MUST never report hardware attestation
    /// even in release builds (`debug_mode = false`, `simulation = false`).
    pub fn hardware_attested(&self) -> bool {
        let config = self.enclave.config();
        config.backend.is_hardware() && !config.simulation && !config.debug_mode
    }

    /// The client-facing intake key encapsulation, present only when privacy
    /// mode is enabled. Consumed by the privacy tests and future callers
    /// (e.g. epoch rotation tooling).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn intake_kem(&self) -> Option<&Arc<KeyEncapsulation>> {
        self.intake_kem.as_ref()
    }

    /// Generate attestation report for the TEE
    pub fn generate_attestation(&self) -> Result<Vec<u8>, crate::tee::TeeError> {
        let report = self.attestation.generate_report(b"neo-node-attestation")?;
        Ok(report.to_bytes())
    }

    /// Shutdown the TEE runtime
    pub fn shutdown(&self) -> Result<(), crate::tee::TeeError> {
        info!(target: "neo::tee", "Shutting down TEE runtime");
        self.enclave.shutdown()
    }

    /// Runs startup self-checks to ensure core TEE logic is operational.
    ///
    /// This validates:
    /// - TEE mempool add/order/proof path
    /// - TEE wallet key creation + signature path
    pub fn run_startup_self_checks(&self) -> Result<(), crate::tee::TeeError> {
        let tx_hash = neo_primitives::random::random_array::<32>();
        let sender = neo_primitives::random::random_array::<20>();
        let payload = STARTUP_SELF_CHECK_WALLET.as_bytes().to_vec();

        self.mempool
            .add_transaction(tx_hash, payload, 1_000, 0, sender)?;

        // Privacy mode: entries stay Encrypted until the TEE decrypt state
        // machine resolves them, so run it before the ordering check.
        if self.privacy_enabled() {
            let summary = self.mempool.resolve_pending();
            if summary.resolved != 1 || summary.rejected != 0 {
                return Err(crate::tee::TeeError::OrderingError(format!(
                    "TEE mempool encrypted self-check failed: resolved {}, rejected {}",
                    summary.resolved, summary.rejected
                )));
            }
        }

        let ordered = self.mempool.get_ordered_hashes(1);
        if ordered.first().copied() != Some(tx_hash) {
            return Err(crate::tee::TeeError::OrderingError(
                "TEE mempool ordering self-check failed".to_string(),
            ));
        }

        let proof = self.mempool.generate_ordering_proof()?;
        if proof.public_key.is_empty() || proof.signature.is_empty() {
            return Err(crate::tee::TeeError::OrderingError(
                "TEE mempool ordering proof self-check failed".to_string(),
            ));
        }
        self.mempool.remove_transaction(&tx_hash);

        let wallet_path = self
            .enclave
            .config()
            .sealed_data_path
            .join("wallet-startup-self-check");
        let wallet = if TeeWalletProvider::is_tee_wallet(&wallet_path) {
            match self.wallet_provider.open_wallet(&wallet_path) {
                Ok(wallet) => wallet,
                Err(err) if is_stale_startup_wallet_error(&err) => {
                    warn!(
                        target: "neo::tee",
                        path = %wallet_path.display(),
                        error = %err,
                        "startup self-check wallet is stale for current sealing key; recreating it"
                    );
                    self.recreate_startup_wallet(&wallet_path)?
                }
                Err(err) => return Err(err),
            }
        } else {
            self.wallet_provider
                .create_wallet(STARTUP_SELF_CHECK_WALLET, &wallet_path)?
        };

        match run_wallet_signing_self_check(&wallet) {
            Ok(()) => {}
            Err(err) if is_stale_startup_wallet_error(&err) => {
                warn!(
                    target: "neo::tee",
                    path = %wallet_path.display(),
                    error = %err,
                    "startup self-check wallet key material is stale; recreating and retrying"
                );
                let recreated_wallet = self.recreate_startup_wallet(&wallet_path)?;
                run_wallet_signing_self_check(&recreated_wallet)?;
            }
            Err(err) => return Err(err),
        }

        Ok(())
    }

    /// Replaces the stale startup self-check wallet at `wallet_path` with a fresh one.
    fn recreate_startup_wallet(
        &self,
        wallet_path: &Path,
    ) -> Result<crate::tee::TeeWallet, crate::tee::TeeError> {
        match std::fs::remove_dir_all(wallet_path) {
            Ok(()) => {}
            Err(io_err) if io_err.kind() == ErrorKind::NotFound => {}
            Err(io_err) => {
                return Err(crate::tee::TeeError::Other(format!(
                    "failed to remove stale startup self-check wallet {}: {io_err}",
                    wallet_path.display()
                )));
            }
        }
        self.wallet_provider
            .create_wallet(STARTUP_SELF_CHECK_WALLET, wallet_path)
    }
}

fn run_wallet_signing_self_check(
    wallet: &crate::tee::TeeWallet,
) -> Result<(), crate::tee::TeeError> {
    if wallet.list_keys().is_empty() {
        let _ = wallet.create_key(Some("startup-self-check".to_string()))?;
    }

    let default_key = wallet
        .default_account()
        .or_else(|| wallet.list_keys().into_iter().next())
        .ok_or_else(|| {
            crate::tee::TeeError::Other(
                "TEE wallet self-check did not produce any keys".to_string(),
            )
        })?;
    let signature = wallet.sign(
        &default_key.script_hash,
        b"neo-node-tee-signature-self-check",
    )?;
    if signature.is_empty() {
        return Err(crate::tee::TeeError::Other(
            "TEE wallet self-check produced an empty signature".to_string(),
        ));
    }

    Ok(())
}

fn is_stale_startup_wallet_error(err: &crate::tee::TeeError) -> bool {
    matches!(
        err,
        crate::tee::TeeError::UnsealingFailed(_) | crate::tee::TeeError::CryptoError(_)
    )
}

fn build_verified_tee_provider(
    backend: crate::tee::TeeBackend,
    env: &TeeRuntimeEnv,
) -> Result<Option<Arc<dyn crate::tee::providers::TeeProvider>>, crate::tee::TeeError> {
    use crate::tee::providers::{
        AmdSevSnpChainVerifier, AmdSevSnpProvider, AwsNitroChainVerifier, AwsNitroProvider,
        IntelSgxDcapVerifier, IntelSgxProvider, IntelTdxDcapVerifier, IntelTdxProvider, TeeBackend,
    };

    let Some(root_path) = env.root_ca_der_path.as_deref() else {
        return Ok(None);
    };
    let root_der = std::fs::read(root_path).map_err(|e| {
        crate::tee::TeeError::enclave_init_error(
            crate::tee::EnclaveInitError::InvalidConfiguration,
            format!(
                "failed to read TEE root CA DER '{}': {e}",
                root_path.display()
            ),
        )
    })?;

    match backend {
        TeeBackend::IntelSgx => Ok(Some(Arc::new(
            IntelSgxProvider::new()
                .with_chain_verifier(Arc::new(IntelSgxDcapVerifier::new(root_der))),
        ))),
        TeeBackend::IntelTdx => Ok(Some(Arc::new(
            IntelTdxProvider::new()
                .with_chain_verifier(Arc::new(IntelTdxDcapVerifier::new(root_der))),
        ))),
        TeeBackend::AwsNitro => Ok(Some(Arc::new(
            AwsNitroProvider::new()
                .with_chain_verifier(Arc::new(AwsNitroChainVerifier::new(root_der))),
        ))),
        TeeBackend::AmdSevSnp => {
            let ask_path = env.amd_ask_der_path.as_deref().ok_or_else(|| {
                crate::tee::TeeError::enclave_init_error(
                    crate::tee::EnclaveInitError::InvalidConfiguration,
                    "AMD SEV-SNP root CA verification requires NEO_TEE_AMD_ASK_DER",
                )
            })?;
            let vcek_path = env.amd_vcek_der_path.as_deref().ok_or_else(|| {
                crate::tee::TeeError::enclave_init_error(
                    crate::tee::EnclaveInitError::InvalidConfiguration,
                    "AMD SEV-SNP root CA verification requires NEO_TEE_AMD_VCEK_DER",
                )
            })?;
            let ask_der = std::fs::read(ask_path).map_err(|e| {
                crate::tee::TeeError::enclave_init_error(
                    crate::tee::EnclaveInitError::InvalidConfiguration,
                    format!("failed to read AMD ASK DER '{}': {e}", ask_path.display()),
                )
            })?;
            let vcek_der = std::fs::read(vcek_path).map_err(|e| {
                crate::tee::TeeError::enclave_init_error(
                    crate::tee::EnclaveInitError::InvalidConfiguration,
                    format!("failed to read AMD VCEK DER '{}': {e}", vcek_path.display()),
                )
            })?;
            Ok(Some(Arc::new(
                AmdSevSnpProvider::new().with_chain_verifier(Arc::new(
                    AmdSevSnpChainVerifier::new(root_der, ask_der, vcek_der),
                )),
            )))
        }
        _ => Ok(None),
    }
}

fn parse_ordering_policy(policy: &str) -> FairOrderingPolicy {
    match policy.to_lowercase().as_str() {
        "fcfs" | "first-come-first-served" => FairOrderingPolicy::FirstComeFirstServed,
        "batched" | "batched-random" => FairOrderingPolicy::BatchedRandom {
            batch_interval_ms: 100,
        },
        "commit-reveal" => FairOrderingPolicy::CommitReveal {
            commit_duration_ms: 500,
            reveal_duration_ms: 500,
        },
        "threshold" | "threshold-encryption" => FairOrderingPolicy::ThresholdEncryption,
        "gas-cap" | "fcfs-gas-cap" => FairOrderingPolicy::FcfsWithGasCap {
            max_gas_multiplier: 2,
        },
        _ => {
            warn!(target: "neo::tee", policy = policy, "Unknown ordering policy, using default (batched-random)");
            FairOrderingPolicy::default()
        }
    }
}

#[cfg(test)]
mod tests;
