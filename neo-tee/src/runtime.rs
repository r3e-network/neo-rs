//! TEE runtime assembly (privacy-mode encryption + enclave/mempool wiring).
//!
//! Phase 3 S6c: sank from neo-node's `tee_integration` module. The RPC-facing
//! `PrivacySubmitter` adapter stays in the assembly layer so this crate remains
//! rpc-free. Gated behind the `integration` feature (default on since Phase 9,
//! F14), which also activates the wallet/protocol/contract edges it needs.

use crate::{
    attestation::AttestationService,
    enclave::{EnclaveConfig, TeeEnclave},
    mempool::{
        CommitteeEpochKey, ContentEncryptionConfig, EncryptionMode, FairOrderingPolicy,
        KeyEncapsulation, TeeMempool, TeeMempoolConfig,
    },
    wallet::TeeWalletProvider,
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
fn pinned_sgx_identity(read: impl Fn(&str) -> Option<String>) -> crate::TeeResult<SgxIdentityPins> {
    let invalid = |name: &str, detail: &str| {
        crate::TeeError::enclave_init_error(
            crate::EnclaveInitError::InvalidConfiguration,
            format!("{name} {detail}"),
        )
    };
    let hash = |name: &str| -> crate::TeeResult<Option<[u8; 32]>> {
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
    CommitteeKey { epoch_id: u64, secret: [u8; 32] },
    /// Enclave sealing key encapsulates payload keys (rollback-floor guarded).
    TeeSealedKey,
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
        }
    }
}

impl PrivacyEncryption {
    /// Resolves the `[privacy]` config section into an encryption mode.
    ///
    /// Fails closed on unknown modes or missing/invalid key material so that
    /// startup names exactly what is missing.
    pub fn resolve(section: &crate::config::PrivacySection) -> Result<Self, String> {
        match section.encryption_mode.as_str() {
            "committee_key" => {
                let hex_text = section
                    .committee_epoch_key_hex
                    .as_deref()
                    .map(str::trim)
                    .ok_or_else(|| {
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
                    epoch_id: section.committee_epoch_id.unwrap_or(1),
                    secret,
                })
            }
            "tee_sealed_key" => Ok(Self::TeeSealedKey),
            other => Err(format!(
                "privacy: unknown encryption_mode \"{other}\" \
                 (expected \"committee_key\" or \"tee_sealed_key\")"
            )),
        }
    }
}

/// TEE runtime state
pub struct TeeRuntime {
    pub enclave: Arc<TeeEnclave>,
    pub wallet_provider: TeeWalletProvider,
    pub mempool: TeeMempool,
    pub attestation: AttestationService,
    /// Resolved privacy-mode configuration; `None` keeps pre-privacy behavior.
    privacy: Option<PrivacyEncryption>,
    /// Client-facing key encapsulation used by the encrypted submission RPC
    /// endpoint. Present only when privacy mode is enabled.
    intake_kem: Option<Arc<KeyEncapsulation>>,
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
    /// behavior. Byte-identical to the behavior before privacy mode existed.
    pub fn new(
        data_path: PathBuf,
        ordering_policy: &str,
        mempool_capacity: usize,
    ) -> Result<Self, crate::TeeError> {
        Self::build(data_path, ordering_policy, mempool_capacity, None)
    }

    /// Initialize the TEE runtime with privacy mode explicitly enabled.
    ///
    /// The mempool stores only ciphertext plus hashes; decrypted payloads are
    /// surfaced only after `resolve_pending` moves entries to `Resolved`.
    pub fn with_privacy(
        data_path: PathBuf,
        ordering_policy: &str,
        mempool_capacity: usize,
        privacy: PrivacyEncryption,
    ) -> Result<Self, crate::TeeError> {
        Self::build(data_path, ordering_policy, mempool_capacity, Some(&privacy))
    }

    fn build(
        data_path: PathBuf,
        ordering_policy: &str,
        mempool_capacity: usize,
        privacy: Option<&PrivacyEncryption>,
    ) -> Result<Self, crate::TeeError> {
        info!(target: "neo::tee", "Initializing TEE runtime");

        // Create enclave configuration
        let allow_simulation = neo_primitives::env::flag("NEO_TEE_ALLOW_SIMULATION", false);
        let simulation = !cfg!(feature = "tee-sgx");
        if simulation && !cfg!(debug_assertions) && !allow_simulation {
            return Err(crate::TeeError::enclave_init_error(
                crate::EnclaveInitError::InvalidConfiguration,
                "TEE simulation mode is not allowed in release builds without NEO_TEE_ALLOW_SIMULATION=1",
            ));
        }

        let pins = pinned_sgx_identity(neo_primitives::env::value)?;
        if pins.is_pinned() && simulation {
            return Err(crate::TeeError::enclave_init_error(
                crate::EnclaveInitError::InvalidConfiguration,
                "SGX identity pins (NEO_TEE_SGX_EXPECTED_MRENCLAVE, NEO_TEE_SGX_EXPECTED_MRSIGNER, \
                 NEO_TEE_SGX_MIN_ISV_SVN) cannot be enforced by a simulated enclave; \
                 refusing to initialize without enforcing them",
            ));
        }

        let enclave_config = EnclaveConfig {
            sealed_data_path: data_path.clone(),
            debug_mode: cfg!(debug_assertions),
            heap_size_mb: 256,
            tcs_count: 4,
            simulation,
            allow_debug_in_production: cfg!(debug_assertions),
            expected_mrenclave: pins.mrenclave,
            expected_mrsigner: pins.mrsigner,
            min_isv_svn: pins.min_isv_svn,
        };

        // Initialize enclave
        let enclave = Arc::new(TeeEnclave::new(enclave_config));
        enclave.initialize()?;

        // Log enclave mode
        if cfg!(feature = "tee-sgx") {
            info!(target: "neo::tee", "TEE enclave initialized in SGX hardware mode");
        } else {
            warn!(target: "neo::tee", "TEE enclave initialized in SIMULATION mode (not secure for production)");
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
        let mempool = match privacy {
            Some(PrivacyEncryption::CommitteeKey { epoch_id, .. }) => {
                TeeMempool::with_content_encryption(
                    enclave.clone(),
                    mempool_config,
                    ContentEncryptionConfig {
                        mode: EncryptionMode::CommitteeKey {
                            epoch_id: *epoch_id,
                        },
                    },
                )?
            }
            _ => TeeMempool::new(enclave.clone(), mempool_config)?,
        };

        // Client-facing intake KEM for the encrypted submission endpoint.
        let intake_kem = privacy.map(|mode| match mode {
            PrivacyEncryption::CommitteeKey { epoch_id, secret } => Arc::new(
                KeyEncapsulation::CommitteeKey(CommitteeEpochKey::from_secret(*epoch_id, *secret)),
            ),
            PrivacyEncryption::TeeSealedKey => {
                Arc::new(KeyEncapsulation::TeeSealed(enclave.clone()))
            }
        });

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

    /// Whether the enclave is hardware-attested: an enclave that is neither
    /// simulated nor a debug enclave. A non-simulated enclave only reaches
    /// `Ready` after its SGX evidence was verified during initialization, so
    /// this is the condition under which signatures and sealed data carry a
    /// hardware TEE boundary rather than a host-sealed one.
    pub fn hardware_attested(&self) -> bool {
        let config = self.enclave.config();
        !config.simulation && !config.debug_mode
    }

    /// The client-facing intake key encapsulation, present only when privacy
    /// mode is enabled. Consumed by the privacy tests and future callers
    /// (e.g. epoch rotation tooling).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn intake_kem(&self) -> Option<&Arc<KeyEncapsulation>> {
        self.intake_kem.as_ref()
    }

    /// Generate attestation report for the TEE
    pub fn generate_attestation(&self) -> Result<Vec<u8>, crate::TeeError> {
        let report = self.attestation.generate_report(b"neo-node-attestation")?;
        Ok(report.to_bytes())
    }

    /// Shutdown the TEE runtime
    pub fn shutdown(&self) -> Result<(), crate::TeeError> {
        info!(target: "neo::tee", "Shutting down TEE runtime");
        self.enclave.shutdown()
    }

    /// Runs startup self-checks to ensure core TEE logic is operational.
    ///
    /// This validates:
    /// - TEE mempool add/order/proof path
    /// - TEE wallet key creation + signature path
    pub fn run_startup_self_checks(&self) -> Result<(), crate::TeeError> {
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
                return Err(crate::TeeError::OrderingError(format!(
                    "TEE mempool encrypted self-check failed: resolved {}, rejected {}",
                    summary.resolved, summary.rejected
                )));
            }
        }

        let ordered = self.mempool.get_ordered_hashes(1);
        if ordered.first().copied() != Some(tx_hash) {
            return Err(crate::TeeError::OrderingError(
                "TEE mempool ordering self-check failed".to_string(),
            ));
        }

        let proof = self.mempool.generate_ordering_proof()?;
        if proof.public_key.is_empty() || proof.signature.is_empty() {
            return Err(crate::TeeError::OrderingError(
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
    ) -> Result<crate::TeeWallet, crate::TeeError> {
        match std::fs::remove_dir_all(wallet_path) {
            Ok(()) => {}
            Err(io_err) if io_err.kind() == ErrorKind::NotFound => {}
            Err(io_err) => {
                return Err(crate::TeeError::Other(format!(
                    "failed to remove stale startup self-check wallet {}: {io_err}",
                    wallet_path.display()
                )));
            }
        }
        self.wallet_provider
            .create_wallet(STARTUP_SELF_CHECK_WALLET, wallet_path)
    }
}

fn run_wallet_signing_self_check(wallet: &crate::TeeWallet) -> Result<(), crate::TeeError> {
    if wallet.list_keys().is_empty() {
        let _ = wallet.create_key(Some("startup-self-check".to_string()))?;
    }

    let default_key = wallet
        .default_account()
        .or_else(|| wallet.list_keys().into_iter().next())
        .ok_or_else(|| {
            crate::TeeError::Other("TEE wallet self-check did not produce any keys".to_string())
        })?;
    let signature = wallet.sign(
        &default_key.script_hash,
        b"neo-node-tee-signature-self-check",
    )?;
    if signature.is_empty() {
        return Err(crate::TeeError::Other(
            "TEE wallet self-check produced an empty signature".to_string(),
        ));
    }

    Ok(())
}

fn is_stale_startup_wallet_error(err: &crate::TeeError) -> bool {
    matches!(
        err,
        crate::TeeError::UnsealingFailed(_) | crate::TeeError::CryptoError(_)
    )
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
mod tests {
    use super::*;
    use neo_cryptography::Hex;
    use tempfile::tempdir;

    #[test]
    fn test_tee_runtime_creation() {
        let temp = tempdir().unwrap();
        let runtime = TeeRuntime::new(temp.path().to_path_buf(), "batched", 1000);

        #[cfg(feature = "tee-sgx")]
        {
            match runtime {
                Err(err) => {
                    std::assert_matches!(
                        err,
                        crate::TeeError::EnclaveInitError { .. },
                        "unexpected error: {err}"
                    );
                }
                Ok(_) => {
                    panic!("tee-sgx should fail closed without verified SGX evidence");
                }
            }
        }

        #[cfg(not(feature = "tee-sgx"))]
        {
            let runtime = runtime.expect("TEE runtime should initialize in simulation mode");
            assert!(runtime.enclave.is_ready());
            // Test builds run a simulated debug enclave, which is never a
            // hardware attestation.
            assert!(!runtime.hardware_attested());
        }
    }

    #[test]
    fn test_tee_runtime_startup_self_checks() {
        let temp = tempdir().unwrap();
        let runtime = TeeRuntime::new(temp.path().to_path_buf(), "batched", 1000);

        #[cfg(feature = "tee-sgx")]
        {
            match runtime {
                Err(err) => {
                    std::assert_matches!(
                        err,
                        crate::TeeError::EnclaveInitError { .. },
                        "unexpected error: {err}"
                    );
                }
                Ok(_) => {
                    panic!("tee-sgx should fail closed without verified SGX evidence");
                }
            }
        }

        #[cfg(not(feature = "tee-sgx"))]
        {
            let runtime = runtime.expect("TEE runtime should initialize in simulation mode");
            runtime
                .run_startup_self_checks()
                .expect("TEE startup self-checks should pass");
        }
    }

    #[test]
    fn test_pinned_sgx_identity_parses_and_rejects_invalid_values() {
        assert!(!pinned_sgx_identity(|_| None).unwrap().is_pinned());

        let pins = pinned_sgx_identity(|name| match name {
            ENV_SGX_EXPECTED_MRENCLAVE => Some("ab".repeat(32)),
            ENV_SGX_MIN_ISV_SVN => Some(" 3 ".to_owned()),
            _ => None,
        })
        .unwrap();
        assert!(pins.is_pinned());
        assert_eq!(pins.mrenclave, Some([0xab; 32]));
        assert_eq!(pins.mrsigner, None);
        assert_eq!(pins.min_isv_svn, 3);

        for (name, value) in [
            (ENV_SGX_EXPECTED_MRENCLAVE, "ab".to_owned()),
            (ENV_SGX_EXPECTED_MRSIGNER, "zz".repeat(32)),
            (ENV_SGX_MIN_ISV_SVN, "0".to_owned()),
            (ENV_SGX_MIN_ISV_SVN, "two".to_owned()),
        ] {
            assert!(
                pinned_sgx_identity(|probe| (probe == name).then(|| value.clone())).is_err(),
                "{name}={value:?} must fail closed"
            );
        }
    }

    #[test]
    fn test_ordering_policy_parsing() {
        std::assert_matches!(
            parse_ordering_policy("fcfs"),
            FairOrderingPolicy::FirstComeFirstServed
        );
        std::assert_matches!(
            parse_ordering_policy("batched"),
            FairOrderingPolicy::BatchedRandom { .. }
        );
        std::assert_matches!(
            parse_ordering_policy("commit-reveal"),
            FairOrderingPolicy::CommitReveal { .. }
        );
    }

    #[cfg(feature = "tee-sgx")]
    #[test]
    fn test_tee_runtime_creation_with_real_sgx_evidence_when_opted_in() {
        if std::env::var("NEO_TEE_RUN_REAL_SGX_TEST").as_deref() != Ok("1") {
            return;
        }

        let temp = tempdir().unwrap();
        let runtime = TeeRuntime::new(temp.path().to_path_buf(), "batched", 1000)
            .expect("real SGX mode requires valid quote + sealing evidence");
        runtime
            .run_startup_self_checks()
            .expect("TEE startup self-checks should pass with real SGX evidence");
    }

    // ------------------------------------------------------------------
    // Privacy mode (strictly opt-in) — default-off and enabled-on behavior
    // ------------------------------------------------------------------

    // The privacy tests below are the only users of these types, and every one of
    // them compiles only when `tee-sgx` is off, so the import is gated the same way.
    #[cfg(not(feature = "tee-sgx"))]
    use crate::mempool::{ContentState, MODE_TEE_SEALED_KEY, MempoolCiphertext};

    #[test]
    fn privacy_encryption_resolve_validates_fail_closed() {
        let mut section = crate::config::PrivacySection::default();
        assert!(!section.enabled);
        assert!(matches!(
            PrivacyEncryption::resolve(&section).unwrap(),
            PrivacyEncryption::TeeSealedKey
        ));

        section.encryption_mode = "committee_key".to_string();
        let err = PrivacyEncryption::resolve(&section).unwrap_err();
        assert!(err.contains("committee_epoch_key_hex"), "unexpected: {err}");

        section.committee_epoch_key_hex = Some("zz".to_string());
        let err = PrivacyEncryption::resolve(&section).unwrap_err();
        assert!(err.contains("hex"), "unexpected: {err}");

        section.committee_epoch_key_hex = Some("ab".repeat(31));
        let err = PrivacyEncryption::resolve(&section).unwrap_err();
        assert!(err.contains("32 bytes"), "unexpected: {err}");

        section.committee_epoch_key_hex = Some("ab".repeat(33));
        let err = PrivacyEncryption::resolve(&section).unwrap_err();
        assert!(err.contains("32 bytes"), "unexpected: {err}");

        section.committee_epoch_key_hex = Some("ab".repeat(32));
        section.committee_epoch_id = Some(5);
        match PrivacyEncryption::resolve(&section).unwrap() {
            PrivacyEncryption::CommitteeKey { epoch_id, .. } => assert_eq!(epoch_id, 5),
            other => panic!("unexpected mode: {other:?}"),
        }

        section.encryption_mode = "bogus".to_string();
        let err = PrivacyEncryption::resolve(&section).unwrap_err();
        assert!(err.contains("unknown encryption_mode"), "unexpected: {err}");
    }

    #[test]
    fn privacy_encryption_debug_redacts_secret() {
        let secret = [0x5Au8; 32];
        let mode = PrivacyEncryption::CommitteeKey {
            epoch_id: 42,
            secret,
        };

        let rendered = format!("{mode:?}");
        assert!(rendered.contains("[REDACTED]"), "unexpected: {rendered}");
        assert!(rendered.contains("42"), "unexpected: {rendered}");
        assert!(!rendered.contains("90, 90"), "secret leaked: {rendered}");
        assert!(
            !rendered.contains(&Hex::encode(secret)),
            "secret leaked: {rendered}"
        );

        assert_eq!(
            format!("{:?}", PrivacyEncryption::TeeSealedKey),
            "TeeSealedKey"
        );
    }

    #[cfg(not(feature = "tee-sgx"))]
    #[test]
    fn privacy_mode_tee_sealed_stores_only_ciphertext() {
        let temp = tempdir().unwrap();
        let runtime = TeeRuntime::with_privacy(
            temp.path().to_path_buf(),
            "fcfs",
            1000,
            PrivacyEncryption::TeeSealedKey,
        )
        .expect("TEE runtime with tee-sealed privacy");

        assert!(runtime.privacy_enabled());
        assert!(runtime.intake_kem().is_some());

        let tx_hash = [3u8; 32];
        let payload = b"privacy-encrypted-intake".to_vec();
        runtime
            .mempool
            .add_transaction(tx_hash, payload.clone(), 1_000, 0, [7u8; 20])
            .unwrap();

        // Host-visible storage is only the ciphertext envelope, never the
        // plaintext payload.
        let stored = runtime
            .mempool
            .get_transaction(&tx_hash)
            .expect("stored entry");
        let envelope =
            MempoolCiphertext::decode(&stored).expect("stored bytes are a ciphertext envelope");
        assert_eq!(envelope.mode, MODE_TEE_SEALED_KEY);
        assert!(
            !stored
                .windows(payload.len())
                .any(|w| w == payload.as_slice())
        );

        // Encrypted entries are invisible to candidate ordering until the TEE
        // decrypt state machine resolves them.
        assert!(runtime.mempool.get_ordered_hashes(10).is_empty());
        assert_eq!(
            runtime.mempool.content_state(&tx_hash),
            Some(ContentState::Encrypted)
        );

        let summary = runtime.mempool.resolve_pending();
        assert_eq!(summary.resolved, 1);
        assert_eq!(summary.rejected, 0);
        assert_eq!(runtime.mempool.get_ordered_hashes(10), vec![tx_hash]);
        assert_eq!(
            runtime
                .mempool
                .get_resolved_transaction(&tx_hash)
                .as_deref(),
            Some(payload.as_slice())
        );
    }

    #[cfg(not(feature = "tee-sgx"))]
    #[test]
    fn privacy_mode_rejected_entry_fails_closed_out_of_candidates() {
        let temp = tempdir().unwrap();
        let runtime = TeeRuntime::with_privacy(
            temp.path().to_path_buf(),
            "fcfs",
            1000,
            PrivacyEncryption::TeeSealedKey,
        )
        .expect("TEE runtime with tee-sealed privacy");

        let tx1_hash = [1u8; 32];
        let tx2_hash = [2u8; 32];
        let payload = b"privacy-rejected-entry".to_vec();

        runtime
            .mempool
            .add_transaction(tx1_hash, payload.clone(), 1_000, 0, [7u8; 20])
            .unwrap();
        runtime
            .mempool
            .add_transaction(tx2_hash, payload.clone(), 1_000, 0, [7u8; 20])
            .unwrap();

        assert_eq!(
            runtime.mempool.content_state(&tx1_hash),
            Some(ContentState::Encrypted)
        );
        assert_eq!(
            runtime.mempool.content_state(&tx2_hash),
            Some(ContentState::Encrypted)
        );

        // Simulate a partial rollback of the floor witness: tx1 burned counter
        // 1 and tx2 counter 2, so a floor of 1 still covers tx1 while tx2 is no
        // longer covered and must fail closed at decapsulation time.
        let floor = crate::enclave::rollback_floor::floor_path(temp.path());
        crate::enclave::rollback_floor::store(&floor, 1).expect("floor store");

        let summary = runtime.mempool.resolve_pending();
        assert_eq!(summary.resolved, 1);
        assert_eq!(summary.rejected, 1);

        // Only the resolved entry enters the candidate ordering.
        assert_eq!(runtime.mempool.get_ordered_hashes(10), vec![tx1_hash]);
        // Rejected fail closed: no plaintext is surfaced and the entry is
        // reported through the rejected list instead.
        assert_eq!(runtime.mempool.get_resolved_transaction(&tx2_hash), None);
        assert_eq!(runtime.mempool.rejected_hashes(), vec![tx2_hash]);
    }

    #[cfg(not(feature = "tee-sgx"))]
    #[test]
    fn privacy_startup_self_checks_pass_when_enabled() {
        for privacy in [
            PrivacyEncryption::TeeSealedKey,
            PrivacyEncryption::CommitteeKey {
                epoch_id: 1,
                secret: [0x33u8; 32],
            },
        ] {
            let temp = tempdir().unwrap();
            let runtime =
                TeeRuntime::with_privacy(temp.path().to_path_buf(), "batched", 1000, privacy)
                    .expect("TEE runtime with privacy");
            runtime
                .run_startup_self_checks()
                .expect("privacy-mode startup self-checks pass");
        }
    }
}
