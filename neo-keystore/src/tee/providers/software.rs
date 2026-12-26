//! Explicitly labeled, OS-hardened software-based TEE provider.
//!
//! Designed for environments without confidential-computing silicon (local
//! development, CI, edge nodes, standard cloud VMs). Applies real host-level
//! defense-in-depth — **without ever claiming hardware isolation**:
//!
//! 1. **CSPRNG root key**: 32 bytes from `neo_primitives::random::random_array`
//!    (never a hardcoded simulation constant), persisted with owner-only ACLs
//!    (`0o600` on Unix, restricted `icacls` ACE on Windows) and never silently
//!    overwritten if corrupt.
//! 2. **Page-locked memory**: held in [`LockedSecret<32>`] (`mlock` +
//!    `MADV_DONTDUMP` on Linux, `VirtualLock` on Windows) and zeroized on drop.
//! 3. **Domain-separated HKDF-SHA256**: sealing keys are derived per directory
//!    context using RFC 5869 HKDF-SHA256.
//! 4. **Honest self-attestation**: emits a JSON token authenticated with
//!    HMAC-SHA256 over the measurement + `report_data`, explicitly stamped with
//!    `security_tier = SecurityTier::Software` and
//!    `crypto_chain_verified = false`. The default [`TeeEvidencePolicy`]
//!    (`require_hardware = true`, `require_crypto_chain_verified = true`)
//!    **rejects** it unless the verifier explicitly opts in to software mode.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use hkdf::Hkdf;
use neo_cryptography::{Hex, Sha256Hasher, ct_hash_eq, hmac_sha256};
use neo_primitives::time_provider::unix_secs;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

use super::{
    SecurityTier, TeeBackend, TeeCapabilities, TeeEvidencePolicy, TeeMeasurement, TeeProvider,
};
use crate::tee::error::{TeeError, TeeResult};
use neo_wallets::memlock::LockedSecret;

const SOFTWARE_ROOT_KEY_FILE: &str = "software_root.key";
const SOFTWARE_HKDF_SALT: &[u8] = b"neo-rs-software-tee-hkdf-salt-v1";
const SOFTWARE_SEALING_INFO_PREFIX: &[u8] = b"neo-rs-software-tee-sealing-v1:";
const SOFTWARE_TOKEN_MAGIC: &str = "neo-software-tee-v1";
const MAX_SOFTWARE_TOKEN_BYTES: usize = 16 * 1024;

/// Honestly labeled HMAC-SHA256 software attestation token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoftwareAttestationToken {
    /// Format version tag (`"neo-software-tee-v1"`).
    pub format: String,
    /// Hex-encoded 32-byte binary measurement (SHA-256 of current executable, or zeroed if unreadable).
    pub primary_measurement_hex: String,
    /// Hex-encoded 64-byte `report_data`.
    pub report_data_hex: String,
    /// Creation timestamp (Unix seconds).
    pub timestamp_secs: u64,
    /// Whether the active root key was successfully page-locked by the OS.
    pub memory_locked: bool,
    /// Explicit warning stamp so consumers can never mistake this for hardware attestation.
    pub warning: String,
    /// Hex-encoded HMAC-SHA256 tag over the canonical token fields.
    pub mac_hex: String,
}

impl SoftwareAttestationToken {
    fn signing_bytes(&self) -> Vec<u8> {
        format!(
            "{}|{}|{}|{}|{}|{}",
            self.format,
            self.primary_measurement_hex,
            self.report_data_hex,
            self.timestamp_secs,
            self.memory_locked,
            self.warning
        )
        .into_bytes()
    }
}

/// Hardened software-only TEE provider (zero hardware root of trust).
#[derive(Clone, Default)]
pub struct SoftwareTeeProvider {
    root_key: Arc<Mutex<Option<LockedSecret<32>>>>,
}

impl std::fmt::Debug for SoftwareTeeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let has_root_key = self.root_key.lock().is_some();
        f.debug_struct("SoftwareTeeProvider")
            .field("has_root_key", &has_root_key)
            .finish()
    }
}

impl SoftwareTeeProvider {
    /// Creates a software TEE provider with lazy CSPRNG root-key initialization.
    #[must_use]
    pub fn new() -> Self {
        Self {
            root_key: Arc::new(Mutex::new(None)),
        }
    }

    /// Loads an existing 32-byte root key from `sealed_data_path` or creates a
    /// new CSPRNG key atomically with owner-only permissions. Refuses to
    /// overwrite a corrupt or wrong-sized key file.
    pub fn load_or_create_root_key(sealed_data_path: &Path) -> TeeResult<LockedSecret<32>> {
        std::fs::create_dir_all(sealed_data_path)?;
        let _ = crate::tee::fs_acl::restrict_owner_only(sealed_data_path);
        let key_path = sealed_data_path.join(SOFTWARE_ROOT_KEY_FILE);
        if key_path.exists() {
            let bytes = Zeroizing::new(std::fs::read(&key_path)?);
            let arr: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
                TeeError::KeyDerivationFailed(format!(
                    "software TEE root key file {key_path:?} has invalid length {} (expected 32); \
                     refusing to overwrite",
                    bytes.len()
                ))
            })?;
            return Ok(LockedSecret::new(arr));
        }

        let generated = LockedSecret::new(neo_primitives::random::random_array::<32>());
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&key_path) {
            Ok(mut file) => {
                file.write_all(generated.as_bytes())?;
                file.sync_all()?;
                drop(file);
                crate::tee::fs_acl::restrict_owner_only(&key_path)?;
                Ok(generated)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Lost a concurrent first-boot race; read the winner's key cleanly.
                let bytes = Zeroizing::new(std::fs::read(&key_path)?);
                let arr: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
                    TeeError::KeyDerivationFailed(format!(
                        "software TEE root key file {key_path:?} has invalid length {} (expected 32)",
                        bytes.len()
                    ))
                })?;
                Ok(LockedSecret::new(arr))
            }
            Err(e) => Err(TeeError::IoError(e)),
        }
    }

    fn ensure_root_key(&self) -> (LockedSecret<32>, bool) {
        let mut guard = self.root_key.lock();
        if let Some(existing) = guard.as_ref() {
            return (existing.clone(), existing.is_locked());
        }
        let created = LockedSecret::new(neo_primitives::random::random_array::<32>());
        let locked = created.is_locked();
        *guard = Some(created.clone());
        (created, locked)
    }

    fn binary_measurement() -> [u8; 32] {
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"neo-rs-software-tee-binary:");
        if let Ok(exe) = std::env::current_exe()
            && let Ok(bytes) = std::fs::read(exe)
        {
            hasher.update(&bytes);
        }
        hasher.finalize()
    }

    /// Issues an HMAC-SHA256 self-signed software attestation token binding `report_data`.
    pub fn issue_token(&self, report_data: &[u8; 64]) -> TeeResult<Vec<u8>> {
        let (root, locked) = self.ensure_root_key();
        let primary = Self::binary_measurement();
        let mut token = SoftwareAttestationToken {
            format: SOFTWARE_TOKEN_MAGIC.to_string(),
            primary_measurement_hex: Hex::encode(primary),
            report_data_hex: Hex::encode(report_data),
            timestamp_secs: unix_secs(),
            memory_locked: locked,
            warning: "software-tee-no-hardware-isolation".to_string(),
            mac_hex: String::new(),
        };
        let mac = hmac_sha256(root.as_bytes(), &token.signing_bytes())
            .map_err(|e| TeeError::CryptoError(format!("software TEE HMAC-SHA256 failed: {e}")))?;
        token.mac_hex = Hex::encode(mac);
        serde_json::to_vec(&token).map_err(TeeError::from)
    }

    fn derive_hkdf_key(
        root: &LockedSecret<32>,
        sealed_data_path: &Path,
    ) -> TeeResult<Zeroizing<[u8; 32]>> {
        let hk = Hkdf::<Sha256>::new(Some(SOFTWARE_HKDF_SALT), root.as_bytes());
        let path_bytes = sealed_data_path.to_string_lossy();
        let mut info = Vec::with_capacity(SOFTWARE_SEALING_INFO_PREFIX.len() + path_bytes.len());
        info.extend_from_slice(SOFTWARE_SEALING_INFO_PREFIX);
        info.extend_from_slice(path_bytes.as_bytes());
        let mut okm = Zeroizing::new([0u8; 32]);
        hk.expand(&info, okm.as_mut()).map_err(|_| {
            TeeError::KeyDerivationFailed("HKDF-SHA256 expansion failed".to_string())
        })?;
        Ok(okm)
    }
}

impl TeeProvider for SoftwareTeeProvider {
    fn backend(&self) -> TeeBackend {
        TeeBackend::Software
    }

    fn capabilities(&self) -> TeeCapabilities {
        TeeCapabilities {
            backend: TeeBackend::Software,
            security_tier: SecurityTier::Software,
            supported_clouds: TeeBackend::Software.supported_clouds().to_vec(),
            hardware_attested_capable: false,
            device_detected: true,
            supports_fresh_quote: true,
            probed_paths: Vec::new(),
            notes:
                "OS-hardened software TEE (CSPRNG root key, owner-only ACLs, mlock/VirtualLock, \
                    HKDF-SHA256, rollback floor). NO hardware isolation or vendor root of trust."
                    .to_string(),
        }
    }

    fn is_available(&self) -> bool {
        true
    }

    fn derive_sealing_key(&self, sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>> {
        let root = Self::load_or_create_root_key(sealed_data_path)?;
        let derived = Self::derive_hkdf_key(&root, sealed_data_path)?;
        *self.root_key.lock() = Some(root);
        Ok(derived)
    }

    fn verify_evidence(
        &self,
        evidence: &[u8],
        policy: &TeeEvidencePolicy,
    ) -> TeeResult<TeeMeasurement> {
        if evidence.is_empty() || evidence.len() > MAX_SOFTWARE_TOKEN_BYTES {
            return Err(TeeError::AttestationFailed(
                "invalid software TEE token size".to_string(),
            ));
        }
        let token: SoftwareAttestationToken = serde_json::from_slice(evidence).map_err(|e| {
            TeeError::AttestationFailed(format!("invalid software TEE token JSON: {e}"))
        })?;
        if token.format != SOFTWARE_TOKEN_MAGIC {
            return Err(TeeError::AttestationFailed(format!(
                "unsupported software TEE token format '{}'",
                token.format
            )));
        }
        let primary = Hex::try_decode(&token.primary_measurement_hex).map_err(|_| {
            TeeError::AttestationFailed("invalid primary_measurement_hex".to_string())
        })?;
        let report_data = Hex::try_decode(&token.report_data_hex)
            .map_err(|_| TeeError::AttestationFailed("invalid report_data_hex".to_string()))?;
        let mac_vec = Hex::try_decode(&token.mac_hex)
            .map_err(|_| TeeError::AttestationFailed("invalid mac_hex".to_string()))?;
        let mac: [u8; 32] = mac_vec.try_into().map_err(|_| {
            TeeError::AttestationFailed("software TEE token MAC must be 32 bytes".to_string())
        })?;

        let mac_verified = match self.root_key.lock().as_ref() {
            Some(root) => {
                let expected =
                    hmac_sha256(root.as_bytes(), &token.signing_bytes()).map_err(|e| {
                        TeeError::CryptoError(format!("software TEE HMAC-SHA256 failed: {e}"))
                    })?;
                if !ct_hash_eq(&expected, &mac) {
                    return Err(TeeError::AttestationFailed(
                        "software TEE token HMAC verification failed".to_string(),
                    ));
                }
                true
            }
            None => {
                return Err(TeeError::AttestationFailed(
                    "software TEE verifier has no initialized local root key; refusing unverified token"
                        .to_string(),
                ));
            }
        };

        let mut claims = BTreeMap::new();
        claims.insert("warning".to_string(), token.warning);
        claims.insert("memory_locked".to_string(), token.memory_locked.to_string());
        claims.insert("local_hmac_verified".to_string(), mac_verified.to_string());
        claims.insert(
            "key_source".to_string(),
            "os-csprng-hkdf-sha256".to_string(),
        );

        let measurement = TeeMeasurement {
            backend: TeeBackend::Software,
            security_tier: SecurityTier::Software,
            report_data,
            primary_measurement: primary,
            secondary_measurements: BTreeMap::new(),
            debug: false,
            svn: Some(1),
            // Software self-MAC is NEVER a hardware vendor certificate chain.
            crypto_chain_verified: false,
            timestamp_secs: Some(token.timestamp_secs),
            raw_evidence: Some(evidence.to_vec()),
            aux_blob: None,
            platform_claims: claims,
        };
        policy.check(&measurement)?;
        Ok(measurement)
    }

    fn attest(&self, report_data: &[u8; 64]) -> TeeResult<TeeMeasurement> {
        let token = self.issue_token(report_data)?;
        let lenient = TeeEvidencePolicy {
            require_hardware: false,
            require_crypto_chain_verified: false,
            ..TeeEvidencePolicy::default()
        };
        self.verify_evidence(&token, &lenient)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_tee_derives_persistent_hkdf_keys_and_never_fakes_hardware() {
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = SoftwareTeeProvider::new();

        // Key persists deterministically per directory, and rejects corrupt files.
        let k1 = provider.derive_sealing_key(dir.path()).expect("first key");
        let k2 = provider.derive_sealing_key(dir.path()).expect("reload key");
        assert_eq!(*k1, *k2);

        let dir2 = tempfile::tempdir().expect("tempdir2");
        let k3 = provider
            .derive_sealing_key(dir2.path())
            .expect("second dir");
        assert_ne!(*k1, *k3);

        // Corrupt root key file must fail closed rather than silently regenerating.
        std::fs::write(dir.path().join(SOFTWARE_ROOT_KEY_FILE), b"short").expect("corrupt write");
        assert!(provider.derive_sealing_key(dir.path()).is_err());

        // Self-attestation is honestly labeled Software & crypto_chain_verified=false.
        let report_data = [0x42u8; 64];
        let token = provider.issue_token(&report_data).expect("issue token");
        // Default strict policy MUST reject software TEE evidence.
        assert!(
            provider
                .verify_evidence(&token, &TeeEvidencePolicy::default())
                .is_err()
        );
        // Explicitly opting into software mode accepts it with verified local HMAC.
        let opt_in = TeeEvidencePolicy {
            require_hardware: false,
            require_crypto_chain_verified: false,
            expected_report_data: Some(report_data.to_vec()),
            ..TeeEvidencePolicy::default()
        };
        let m = provider
            .verify_evidence(&token, &opt_in)
            .expect("opt-in software verification");
        assert_eq!(m.security_tier, SecurityTier::Software);
        assert!(!m.crypto_chain_verified);
        assert_eq!(
            m.platform_claims
                .get("local_hmac_verified")
                .map(String::as_str),
            Some("true")
        );

        // Tampered token fails HMAC verification even under opt-in policy.
        let mut parsed: SoftwareAttestationToken = serde_json::from_slice(&token).unwrap();
        parsed.timestamp_secs += 1;
        let tampered = serde_json::to_vec(&parsed).unwrap();
        assert!(provider.verify_evidence(&tampered, &opt_in).is_err());
    }
}
