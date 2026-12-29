//! ARM Confidential Compute Architecture (CCA / Realm) provider.
//!
//! Models Realm attestation claims (`RIM`, `REM0..REM3`, `RPV`, `challenge`,
//! `platform_svn`, `debug`) exposed by ARMv9 CCA hosts (`/dev/cca`,
//! `configfs-tsm`). Accepts a strict canonical JSON claim bundle for
//! cross-platform verification; cryptographic COSE/EAT signature-chain
//! verification against the ARM HES/platform root of trust attaches via
//! [`ChainVerifier`].

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use neo_cryptography::Hex;
use serde::Deserialize;
use zeroize::Zeroizing;

use super::{
    ChainVerifier, SecurityTier, TeeBackend, TeeCapabilities, TeeEvidencePolicy, TeeMeasurement,
    TeeProvider, any_path_exists,
};
use crate::tee::error::{TeeError, TeeResult};

const CCA_DEVICE_PATHS: &[&str] = &["/dev/cca"];
const CCA_TSM_PROVIDERS: &[&str] = &["cca_guest", "arm_cca"];
const MAX_CCA_TOKEN_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
struct RawArmCcaToken {
    rim: String,
    #[serde(default)]
    rem: Vec<String>,
    #[serde(default)]
    rpv: Option<String>,
    #[serde(default)]
    challenge: Option<String>,
    #[serde(default)]
    hash_algo: Option<String>,
    #[serde(default)]
    platform_svn: Option<u64>,
    #[serde(default)]
    debug: Option<bool>,
}

/// Parsed ARM CCA Realm attestation claim bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmCcaToken {
    /// Realm Initial Measurement (`RIM`, 32/48/64 bytes).
    pub rim: Vec<u8>,
    /// Up to 4 Realm Extensible Measurements (`REM0..REM3`).
    pub rem: Vec<Vec<u8>>,
    /// Realm Personalization Value (`RPV`).
    pub rpv: Vec<u8>,
    /// Verifier challenge / report data.
    pub challenge: Vec<u8>,
    /// Declared hash algorithm (`"sha-256"` / `"sha-512"`).
    pub hash_algo: String,
    /// Platform security version number if supplied.
    pub platform_svn: Option<u64>,
    /// Whether the Realm or platform lifecycle is debug-enabled.
    pub debug: bool,
}

fn decode_hex_field(name: &str, value: &str) -> TeeResult<Vec<u8>> {
    let trimmed = value.trim();
    let hex_body = trimmed.strip_prefix("0x").unwrap_or(trimmed);
    Hex::try_decode(hex_body)
        .map_err(|_| TeeError::AttestationFailed(format!("invalid hex in ARM CCA field '{name}'")))
}

/// Strictly parses an ARM CCA Realm JSON claim bundle (structural validation only).
pub fn parse_arm_cca_token(raw: &[u8]) -> TeeResult<ArmCcaToken> {
    if raw.is_empty() || raw.len() > MAX_CCA_TOKEN_BYTES {
        return Err(TeeError::AttestationFailed(
            "invalid ARM CCA token size".to_string(),
        ));
    }
    let parsed: RawArmCcaToken = serde_json::from_slice(raw)
        .map_err(|e| TeeError::AttestationFailed(format!("invalid ARM CCA token JSON: {e}")))?;
    let rim = decode_hex_field("rim", &parsed.rim)?;
    if !matches!(rim.len(), 32 | 48 | 64) {
        return Err(TeeError::AttestationFailed(format!(
            "ARM CCA RIM length must be 32, 48, or 64 bytes, got {}",
            rim.len()
        )));
    }
    if parsed.rem.len() > 4 {
        return Err(TeeError::AttestationFailed(format!(
            "ARM CCA supports at most 4 REM registers, got {}",
            parsed.rem.len()
        )));
    }
    let mut rem = Vec::with_capacity(parsed.rem.len());
    for (idx, reg) in parsed.rem.iter().enumerate() {
        let bytes = decode_hex_field(&format!("rem{idx}"), reg)?;
        if bytes.len() != rim.len() {
            return Err(TeeError::AttestationFailed(format!(
                "ARM CCA REM{idx} length {} does not match RIM length {}",
                bytes.len(),
                rim.len()
            )));
        }
        rem.push(bytes);
    }
    let rpv = match parsed.rpv {
        Some(v) => decode_hex_field("rpv", &v)?,
        None => Vec::new(),
    };
    let challenge = match parsed.challenge {
        Some(v) => decode_hex_field("challenge", &v)?,
        None => Vec::new(),
    };
    let hash_algo = parsed.hash_algo.unwrap_or_else(|| match rim.len() {
        64 => "sha-512".to_string(),
        48 => "sha-384".to_string(),
        _ => "sha-256".to_string(),
    });
    Ok(ArmCcaToken {
        rim,
        rem,
        rpv,
        challenge,
        hash_algo,
        platform_svn: parsed.platform_svn,
        debug: parsed.debug != Some(false),
    })
}

/// ARM Confidential Compute Architecture (Realm) provider.
#[derive(Default)]
pub struct ArmCcaProvider {
    chain_verifier: Option<Arc<dyn ChainVerifier>>,
}

impl std::fmt::Debug for ArmCcaProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArmCcaProvider")
            .field("has_chain_verifier", &self.chain_verifier.is_some())
            .finish()
    }
}

impl ArmCcaProvider {
    /// Creates an ARM CCA provider (structural validation only; default policy fails closed).
    #[must_use]
    pub fn new() -> Self {
        Self {
            chain_verifier: None,
        }
    }

    /// Attaches an ARM HES / COSE-EAT certificate-chain verifier.
    #[must_use]
    pub fn with_chain_verifier(mut self, verifier: Arc<dyn ChainVerifier>) -> Self {
        self.chain_verifier = Some(verifier);
        self
    }
}

impl TeeProvider for ArmCcaProvider {
    fn backend(&self) -> TeeBackend {
        TeeBackend::ArmCca
    }

    fn capabilities(&self) -> TeeCapabilities {
        let tsm = super::configfs_tsm::has_provider(CCA_TSM_PROVIDERS);
        let mut probed_paths: Vec<String> =
            CCA_DEVICE_PATHS.iter().map(|s| (*s).to_string()).collect();
        probed_paths.push(super::configfs_tsm::TSM_REPORT_ROOT.to_string());
        TeeCapabilities {
            backend: TeeBackend::ArmCca,
            security_tier: SecurityTier::HardwareConfidentialVm,
            supported_clouds: TeeBackend::ArmCca.supported_clouds().to_vec(),
            hardware_attested_capable: true,
            device_detected: any_path_exists(CCA_DEVICE_PATHS) || tsm,
            supports_fresh_quote: tsm,
            probed_paths,
            notes: "Validates ARM CCA Realm claim bundles (RIM/REM0..3/RPV/challenge). Attach a \
                    COSE/HES ChainVerifier to mark crypto_chain_verified=true."
                .to_string(),
        }
    }

    fn is_available(&self) -> bool {
        any_path_exists(CCA_DEVICE_PATHS) || super::configfs_tsm::has_provider(CCA_TSM_PROVIDERS)
    }

    fn derive_sealing_key(&self, _sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>> {
        Err(TeeError::FeatureNotEnabled(
            "ARM CCA sealing requires a key-broker release bound to a verified Realm token \
             (refusing host-only derivation)"
                .to_string(),
        ))
    }

    fn verify_evidence(
        &self,
        evidence: &[u8],
        policy: &TeeEvidencePolicy,
    ) -> TeeResult<TeeMeasurement> {
        let parsed = parse_arm_cca_token(evidence)?;
        let crypto_chain_verified = match &self.chain_verifier {
            Some(v) => v.verify_chain(TeeBackend::ArmCca, evidence)?,
            None => false,
        };
        let mut secondary = BTreeMap::new();
        for (idx, reg) in parsed.rem.iter().enumerate() {
            secondary.insert(format!("rem{idx}"), reg.clone());
        }
        if !parsed.rpv.is_empty() {
            secondary.insert("rpv".to_string(), parsed.rpv);
        }
        let mut claims = BTreeMap::new();
        claims.insert("hash_algo".to_string(), parsed.hash_algo);
        let measurement = TeeMeasurement {
            backend: TeeBackend::ArmCca,
            security_tier: SecurityTier::HardwareConfidentialVm,
            report_data: parsed.challenge,
            primary_measurement: parsed.rim,
            secondary_measurements: secondary,
            debug: parsed.debug,
            svn: parsed.platform_svn,
            crypto_chain_verified,
            timestamp_secs: None,
            raw_evidence: Some(evidence.to_vec()),
            aux_blob: None,
            platform_claims: claims,
        };
        policy.check(&measurement)?;
        Ok(measurement)
    }

    fn attest(&self, report_data: &[u8; 64]) -> TeeResult<TeeMeasurement> {
        let tsm = super::configfs_tsm::request_tsm_report(report_data)?;
        super::configfs_tsm::ensure_provider(&tsm, CCA_TSM_PROVIDERS)?;
        let policy = TeeEvidencePolicy {
            allowed_backends: vec![TeeBackend::ArmCca],
            // Fail closed: never downgrade cryptographic chain verification when no verifier is attached.
            require_crypto_chain_verified: true,
            expected_report_data: Some(report_data.to_vec()),
            ..TeeEvidencePolicy::default()
        };
        let mut measurement = self.verify_evidence(&tsm.outblob, &policy)?;
        measurement.aux_blob = tsm.auxblob;
        Ok(measurement)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_cca_token_parses_and_fails_closed() {
        let raw = serde_json::json!({
            "rim": "11".repeat(32),
            "rem": ["22".repeat(32), "33".repeat(32)],
            "rpv": "44".repeat(64),
            "challenge": "55".repeat(64),
            "platform_svn": 2,
            "debug": false
        })
        .to_string();
        let provider = ArmCcaProvider::new();
        assert!(
            provider
                .verify_evidence(raw.as_bytes(), &TeeEvidencePolicy::default())
                .is_err()
        );
        let mut policy = TeeEvidencePolicy {
            require_crypto_chain_verified: false,
            expected_primary_measurement: Some(vec![0x11; 32]),
            expected_report_data: Some(vec![0x55; 64]),
            min_svn: Some(2),
            ..TeeEvidencePolicy::default()
        };
        policy
            .expected_secondary_measurements
            .insert("rem0".to_string(), vec![0x22; 32]);
        let m = provider
            .verify_evidence(raw.as_bytes(), &policy)
            .expect("valid CCA token");
        assert!(!m.crypto_chain_verified);
        assert_eq!(
            m.platform_claims.get("hash_algo").map(String::as_str),
            Some("sha-256")
        );

        let bad_rem = serde_json::json!({
            "rim": "11".repeat(32),
            "rem": ["22".repeat(16)]
        })
        .to_string();
        assert!(parse_arm_cca_token(bad_rem.as_bytes()).is_err());

        let omitted_debug = serde_json::json!({
            "rim": "11".repeat(32)
        })
        .to_string();
        let parsed = parse_arm_cca_token(omitted_debug.as_bytes()).expect("parses");
        assert!(parsed.debug, "omitted debug claim must fail closed");
        let strict_policy = TeeEvidencePolicy {
            require_crypto_chain_verified: false,
            allow_debug: false,
            ..TeeEvidencePolicy::default()
        };
        assert!(
            provider
                .verify_evidence(omitted_debug.as_bytes(), &strict_policy)
                .is_err()
        );
    }
}
