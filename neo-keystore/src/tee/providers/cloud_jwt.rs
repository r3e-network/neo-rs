//! Cloud confidential-computing JWT attestation providers (Azure MAA & GCP Confidential Space).
//!
//! Covers:
//! - [`AzureConfidentialProvider`]: Microsoft Azure Attestation (MAA) JWTs
//!   (`*.attest.azure.net`) for Azure SEV-SNP, TDX, and SGX confidential workloads.
//! - [`GcpConfidentialProvider`]: Google Cloud Confidential Space / Confidential VM
//!   OIDC JWTs (`https://confidentialcomputing.googleapis.com`).
//!
//! # Security Honesty
//!
//! [`parse_jwt_claims`] performs strict bounded base64url + JSON structural
//! parsing (rejecting `alg: "none"` and oversized/malformed tokens), and leaves
//! `crypto_chain_verified = false` unless the caller attaches a real JWKS /
//! certificate-chain [`ChainVerifier`].

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use neo_cryptography::Hex;
use serde_json::Value;
use zeroize::Zeroizing;

use super::{
    ChainVerifier, SecurityTier, TeeBackend, TeeCapabilities, TeeEvidencePolicy, TeeMeasurement,
    TeeProvider, any_path_exists,
};
use crate::tee::error::{TeeError, TeeResult};

const MAX_JWT_BYTES: usize = 64 * 1024;
const GCP_CONFIDENTIAL_ISSUER: &str = "https://confidentialcomputing.googleapis.com";
const CLOUD_CVM_DEVICE_PATHS: &[&str] = &["/dev/sev-guest", "/dev/tdx_guest", "/dev/tdx-guest"];
const CLOUD_CVM_TSM_PROVIDERS: &[&str] = &["sev_guest", "tdx_guest"];

/// Parsed JOSE header and JSON payload of a cloud attestation JWT.
#[derive(Debug, Clone)]
pub struct JwtAttestationClaims {
    /// JOSE signature algorithm header (`alg`). Never `"none"`.
    pub alg: String,
    /// Optional JOSE key identifier (`kid`).
    pub kid: Option<String>,
    /// Issuer claim (`iss`).
    pub iss: String,
    /// Issued-at Unix timestamp (`iat`).
    pub iat: Option<u64>,
    /// Not-before Unix timestamp (`nbf`).
    pub nbf: Option<u64>,
    /// Expiration Unix timestamp (`exp`).
    pub exp: Option<u64>,
    /// Full decoded JSON payload claims.
    pub payload: Value,
}

/// Decodes RFC 4648 base64url (padded or unpadded) with strict validation
/// (rejecting whitespace, invalid characters, and non-canonical trailing bits).
fn decode_base64url(input: &str) -> TeeResult<Vec<u8>> {
    let stripped = input.trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(stripped).map_err(|err| {
        TeeError::AttestationFailed(format!("invalid base64url in attestation JWT: {err}"))
    })
}

/// Strictly parses a 3-part JWS/JWT attestation token (structural validation only;
/// does NOT verify the JOSE signature).
pub fn parse_jwt_claims(token: &[u8]) -> TeeResult<JwtAttestationClaims> {
    if token.is_empty() || token.len() > MAX_JWT_BYTES {
        return Err(TeeError::AttestationFailed(
            "invalid cloud attestation JWT size".to_string(),
        ));
    }
    let text = std::str::from_utf8(token).map_err(|_| {
        TeeError::AttestationFailed("cloud attestation JWT is not valid UTF-8".to_string())
    })?;
    let mut parts = text.trim().split('.');
    let header_b64 = parts
        .next()
        .ok_or_else(|| TeeError::AttestationFailed("missing JWT header segment".to_string()))?;
    let payload_b64 = parts
        .next()
        .ok_or_else(|| TeeError::AttestationFailed("missing JWT payload segment".to_string()))?;
    let sig_b64 = parts
        .next()
        .ok_or_else(|| TeeError::AttestationFailed("missing JWT signature segment".to_string()))?;
    if parts.next().is_some() {
        return Err(TeeError::AttestationFailed(
            "attestation JWT must contain exactly 3 dot-separated segments".to_string(),
        ));
    }
    let sig = decode_base64url(sig_b64)?;
    if sig.is_empty() {
        return Err(TeeError::AttestationFailed(
            "attestation JWT signature segment is empty".to_string(),
        ));
    }

    let header_json: Value = serde_json::from_slice(&decode_base64url(header_b64)?)
        .map_err(|e| TeeError::AttestationFailed(format!("invalid JWT header JSON: {e}")))?;
    let alg = header_json
        .get("alg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| TeeError::AttestationFailed("JWT header missing 'alg'".to_string()))?
        .to_string();
    if alg.eq_ignore_ascii_case("none") {
        return Err(TeeError::AttestationFailed(
            "unsigned JWT (alg=none) is rejected".to_string(),
        ));
    }
    let kid = header_json
        .get("kid")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let payload: Value = serde_json::from_slice(&decode_base64url(payload_b64)?)
        .map_err(|e| TeeError::AttestationFailed(format!("invalid JWT payload JSON: {e}")))?;
    let iss = payload
        .get("iss")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| TeeError::AttestationFailed("JWT payload missing 'iss'".to_string()))?
        .to_string();

    Ok(JwtAttestationClaims {
        alg,
        kid,
        iss,
        iat: payload.get("iat").and_then(Value::as_u64),
        nbf: payload.get("nbf").and_then(Value::as_u64),
        exp: payload.get("exp").and_then(Value::as_u64),
        payload,
    })
}

fn check_jwt_temporal_window(
    claims: &JwtAttestationClaims,
    policy: &TeeEvidencePolicy,
) -> TeeResult<()> {
    let now = policy
        .now_secs
        .unwrap_or_else(neo_primitives::time_provider::unix_secs);
    let exp = claims.exp.ok_or_else(|| {
        TeeError::AttestationFailed("attestation JWT missing required 'exp' claim".to_string())
    })?;
    if now >= exp {
        return Err(TeeError::AttestationFailed(format!(
            "attestation JWT expired (exp={exp}, now={now})"
        )));
    }
    if let Some(nbf) = claims.nbf
        && now.saturating_add(60) < nbf
    {
        return Err(TeeError::AttestationFailed(format!(
            "attestation JWT is not yet valid (nbf={nbf}, now={now})"
        )));
    }
    Ok(())
}

fn decode_hex_claim(v: Option<&Value>) -> Vec<u8> {
    let Some(s) = v.and_then(Value::as_str) else {
        return Vec::new();
    };
    Hex::try_decode(s.trim().strip_prefix("0x").unwrap_or(s.trim()))
        .unwrap_or_else(|_| s.as_bytes().to_vec())
}

/// Microsoft Azure Attestation (MAA) provider for Confidential VMs & Containers.
#[derive(Default)]
pub struct AzureConfidentialProvider {
    chain_verifier: Option<Arc<dyn ChainVerifier>>,
}

impl std::fmt::Debug for AzureConfidentialProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AzureConfidentialProvider")
            .field("has_chain_verifier", &self.chain_verifier.is_some())
            .finish()
    }
}

impl AzureConfidentialProvider {
    /// Creates an Azure MAA provider (structural validation only; default policy fails closed).
    #[must_use]
    pub fn new() -> Self {
        Self {
            chain_verifier: None,
        }
    }

    /// Attaches a JWKS / certificate-chain verifier for MAA RS256/ES256 tokens.
    #[must_use]
    pub fn with_chain_verifier(mut self, verifier: Arc<dyn ChainVerifier>) -> Self {
        self.chain_verifier = Some(verifier);
        self
    }

    fn is_valid_maa_issuer(iss: &str) -> bool {
        let Some(rest) = iss.strip_prefix("https://") else {
            return false;
        };
        if rest.contains(['@', '?', '#', '\\', ':']) || rest.chars().any(char::is_whitespace) {
            return false;
        }
        let host = rest.strip_suffix('/').unwrap_or(rest);
        if host.contains('/') {
            return false;
        }
        let Some(subdomain) = host.strip_suffix(".attest.azure.net") else {
            return false;
        };
        !subdomain.is_empty()
            && subdomain.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    }
}

impl TeeProvider for AzureConfidentialProvider {
    fn backend(&self) -> TeeBackend {
        TeeBackend::AzureConfidential
    }

    fn capabilities(&self) -> TeeCapabilities {
        let tsm = super::configfs_tsm::has_provider(CLOUD_CVM_TSM_PROVIDERS);
        let mut probed_paths: Vec<String> = CLOUD_CVM_DEVICE_PATHS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        probed_paths.push(super::configfs_tsm::TSM_REPORT_ROOT.to_string());
        TeeCapabilities {
            backend: TeeBackend::AzureConfidential,
            security_tier: SecurityTier::HardwareConfidentialVm,
            supported_clouds: TeeBackend::AzureConfidential.supported_clouds().to_vec(),
            hardware_attested_capable: true,
            device_detected: any_path_exists(CLOUD_CVM_DEVICE_PATHS) || tsm,
            supports_fresh_quote: false,
            probed_paths,
            notes:
                "Validates Microsoft Azure Attestation (MAA) JWT claims for sevsnpvm/tdxvm/sgx. \
                    Attach a JWKS ChainVerifier to mark crypto_chain_verified=true."
                    .to_string(),
        }
    }

    fn is_available(&self) -> bool {
        any_path_exists(CLOUD_CVM_DEVICE_PATHS)
            || super::configfs_tsm::has_provider(CLOUD_CVM_TSM_PROVIDERS)
    }

    fn derive_sealing_key(&self, _sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>> {
        Err(TeeError::FeatureNotEnabled(
            "Azure Confidential sealing requires Azure Key Vault Managed HSM SKR bound to an \
             MAA token (refusing host-only derivation)"
                .to_string(),
        ))
    }

    fn verify_evidence(
        &self,
        evidence: &[u8],
        policy: &TeeEvidencePolicy,
    ) -> TeeResult<TeeMeasurement> {
        let claims = parse_jwt_claims(evidence)?;
        if !Self::is_valid_maa_issuer(&claims.iss) {
            return Err(TeeError::AttestationFailed(format!(
                "unexpected Azure MAA issuer '{}'",
                claims.iss
            )));
        }
        check_jwt_temporal_window(&claims, policy)?;

        let att_type = claims
            .payload
            .get("x-ms-attestation-type")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| {
                TeeError::AttestationFailed(
                    "Azure MAA token missing 'x-ms-attestation-type'".to_string(),
                )
            })?;
        if !matches!(att_type.as_str(), "sevsnpvm" | "tdxvm" | "sgx") {
            return Err(TeeError::AttestationFailed(format!(
                "unsupported Azure MAA attestation type '{att_type}'"
            )));
        }

        let crypto_chain_verified = match &self.chain_verifier {
            Some(v) => v.verify_chain(TeeBackend::AzureConfidential, evidence)?,
            None => false,
        };

        let p = &claims.payload;
        // Fail closed when the attestation type's own debug claim is absent or
        // non-boolean (only explicit `false` clears debug mode), while still
        // flagging `debug = true` if any other platform debug claim is `true`.
        let type_specific_debug = match att_type.as_str() {
            "sevsnpvm" => {
                p.get("x-ms-sevsnpvm-is-debuggable")
                    .and_then(Value::as_bool)
                    != Some(false)
            }
            "sgx" => p.get("x-ms-sgx-is-debuggable").and_then(Value::as_bool) != Some(false),
            "tdxvm" => p.get("x-ms-tdx-debug").and_then(Value::as_bool) != Some(false),
            _ => true,
        };
        let debug = type_specific_debug
            || p.get("x-ms-sevsnpvm-is-debuggable")
                .and_then(Value::as_bool)
                == Some(true)
            || p.get("x-ms-sgx-is-debuggable").and_then(Value::as_bool) == Some(true)
            || p.get("x-ms-tdx-debug").and_then(Value::as_bool) == Some(true);

        let primary_measurement = match att_type.as_str() {
            "sevsnpvm" => decode_hex_claim(p.get("x-ms-sevsnpvm-launchmeasurement")),
            "tdxvm" => decode_hex_claim(p.get("x-ms-tdx-mr-td")),
            "sgx" => decode_hex_claim(p.get("x-ms-sgx-mrenclave")),
            _ => Vec::new(),
        };
        let report_data = match att_type.as_str() {
            "sevsnpvm" => decode_hex_claim(p.get("x-ms-sevsnpvm-reportdata")),
            "tdxvm" => decode_hex_claim(p.get("x-ms-tdx-report-data")),
            "sgx" => decode_hex_claim(p.get("x-ms-sgx-report-data")),
            _ => Vec::new(),
        };

        let mut secondary = BTreeMap::new();
        for (claim, key) in [
            ("x-ms-sevsnpvm-hostdata", "host_data"),
            ("x-ms-sgx-mrsigner", "mrsigner"),
            ("x-ms-tdx-rtmr0", "rtmr0"),
            ("x-ms-tdx-rtmr1", "rtmr1"),
            ("x-ms-tdx-rtmr2", "rtmr2"),
            ("x-ms-tdx-rtmr3", "rtmr3"),
        ] {
            let val = decode_hex_claim(p.get(claim));
            if !val.is_empty() {
                secondary.insert(key.to_string(), val);
            }
        }
        let svn = p
            .get("x-ms-sevsnpvm-guestsvn")
            .or_else(|| p.get("x-ms-sgx-svn"))
            .and_then(Value::as_u64);

        let mut platform_claims = BTreeMap::new();
        platform_claims.insert("iss".to_string(), claims.iss);
        platform_claims.insert("alg".to_string(), claims.alg);
        platform_claims.insert("x-ms-attestation-type".to_string(), att_type);
        if let Some(kid) = claims.kid {
            platform_claims.insert("kid".to_string(), kid);
        }
        if let Some(compliance) = p
            .get("x-ms-isolation-tee")
            .and_then(|v| v.get("x-ms-compliance-status"))
            .and_then(Value::as_str)
        {
            platform_claims.insert("x-ms-compliance-status".to_string(), compliance.to_string());
        }

        let measurement = TeeMeasurement {
            backend: TeeBackend::AzureConfidential,
            security_tier: SecurityTier::HardwareConfidentialVm,
            report_data,
            primary_measurement,
            secondary_measurements: secondary,
            debug,
            svn,
            crypto_chain_verified,
            timestamp_secs: claims.iat,
            raw_evidence: Some(evidence.to_vec()),
            aux_blob: None,
            platform_claims,
        };
        policy.check(&measurement)?;
        Ok(measurement)
    }

    fn attest(&self, _report_data: &[u8; 64]) -> TeeResult<TeeMeasurement> {
        Err(TeeError::FeatureNotEnabled(
            "Azure MAA token minting requires submitting hardware evidence to an MAA endpoint"
                .to_string(),
        ))
    }
}

/// Google Cloud Confidential VM / Confidential Space OIDC JWT provider.
#[derive(Default)]
pub struct GcpConfidentialProvider {
    chain_verifier: Option<Arc<dyn ChainVerifier>>,
}

impl std::fmt::Debug for GcpConfidentialProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcpConfidentialProvider")
            .field("has_chain_verifier", &self.chain_verifier.is_some())
            .finish()
    }
}

impl GcpConfidentialProvider {
    /// Creates a GCP Confidential provider (structural validation only; default policy fails closed).
    #[must_use]
    pub fn new() -> Self {
        Self {
            chain_verifier: None,
        }
    }

    /// Attaches a Google OIDC JWKS verifier for Confidential Space tokens.
    #[must_use]
    pub fn with_chain_verifier(mut self, verifier: Arc<dyn ChainVerifier>) -> Self {
        self.chain_verifier = Some(verifier);
        self
    }
}

impl TeeProvider for GcpConfidentialProvider {
    fn backend(&self) -> TeeBackend {
        TeeBackend::GcpConfidential
    }

    fn capabilities(&self) -> TeeCapabilities {
        let tsm = super::configfs_tsm::has_provider(CLOUD_CVM_TSM_PROVIDERS);
        let mut probed_paths: Vec<String> = CLOUD_CVM_DEVICE_PATHS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        probed_paths.push(super::configfs_tsm::TSM_REPORT_ROOT.to_string());
        TeeCapabilities {
            backend: TeeBackend::GcpConfidential,
            security_tier: SecurityTier::HardwareConfidentialVm,
            supported_clouds: TeeBackend::GcpConfidential.supported_clouds().to_vec(),
            hardware_attested_capable: true,
            device_detected: any_path_exists(CLOUD_CVM_DEVICE_PATHS) || tsm,
            supports_fresh_quote: false,
            probed_paths,
            notes: "Validates Google Cloud Confidential Space OIDC JWT claims (hwmodel, secboot, \
                    dbgstat, submods.container.image_digest). Attach a JWKS ChainVerifier to mark \
                    crypto_chain_verified=true."
                .to_string(),
        }
    }

    fn is_available(&self) -> bool {
        any_path_exists(CLOUD_CVM_DEVICE_PATHS)
            || super::configfs_tsm::has_provider(CLOUD_CVM_TSM_PROVIDERS)
    }

    fn derive_sealing_key(&self, _sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>> {
        Err(TeeError::FeatureNotEnabled(
            "GCP Confidential sealing requires Cloud KMS Workload Identity Federation bound to a \
             verified attestation token (refusing host-only derivation)"
                .to_string(),
        ))
    }

    fn verify_evidence(
        &self,
        evidence: &[u8],
        policy: &TeeEvidencePolicy,
    ) -> TeeResult<TeeMeasurement> {
        let claims = parse_jwt_claims(evidence)?;
        if claims.iss != GCP_CONFIDENTIAL_ISSUER {
            return Err(TeeError::AttestationFailed(format!(
                "unexpected GCP Confidential issuer '{}'",
                claims.iss
            )));
        }
        check_jwt_temporal_window(&claims, policy)?;

        let p = &claims.payload;
        let hwmodel = p
            .get("hwmodel")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                TeeError::AttestationFailed("GCP Confidential JWT missing 'hwmodel'".to_string())
            })?
            .to_string();
        if p.get("secboot").and_then(Value::as_bool) != Some(true) {
            return Err(TeeError::AttestationFailed(
                "GCP Confidential JWT must explicitly report secboot=true".to_string(),
            ));
        }

        let dbgstat = p
            .get("dbgstat")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let debug = !matches!(dbgstat, "disabled" | "disabled-since-boot");

        let crypto_chain_verified = match &self.chain_verifier {
            Some(v) => v.verify_chain(TeeBackend::GcpConfidential, evidence)?,
            None => false,
        };

        let primary_measurement = p
            .get("submods")
            .and_then(|v| v.get("container"))
            .and_then(|v| v.get("image_digest"))
            .and_then(Value::as_str)
            .map_or_default(|s| s.as_bytes().to_vec());

        let report_data = match p.get("eat_nonce") {
            Some(Value::String(s)) => s.as_bytes().to_vec(),
            Some(Value::Array(arr)) => arr
                .first()
                .and_then(Value::as_str)
                .map_or_default(|s| s.as_bytes().to_vec()),
            _ => Vec::new(),
        };

        let mut platform_claims = BTreeMap::new();
        platform_claims.insert("iss".to_string(), claims.iss);
        platform_claims.insert("alg".to_string(), claims.alg);
        platform_claims.insert("hwmodel".to_string(), hwmodel);
        platform_claims.insert("dbgstat".to_string(), dbgstat.to_string());
        if let Some(swname) = p.get("swname").and_then(Value::as_str) {
            platform_claims.insert("swname".to_string(), swname.to_string());
        }
        if let Some(kid) = claims.kid {
            platform_claims.insert("kid".to_string(), kid);
        }

        let measurement = TeeMeasurement {
            backend: TeeBackend::GcpConfidential,
            security_tier: SecurityTier::HardwareConfidentialVm,
            report_data,
            primary_measurement,
            secondary_measurements: BTreeMap::new(),
            debug,
            svn: None,
            crypto_chain_verified,
            timestamp_secs: claims.iat,
            raw_evidence: Some(evidence.to_vec()),
            aux_blob: None,
            platform_claims,
        };
        policy.check(&measurement)?;
        Ok(measurement)
    }

    fn attest(&self, _report_data: &[u8; 64]) -> TeeResult<TeeMeasurement> {
        Err(TeeError::FeatureNotEnabled(
            "GCP Confidential Space token minting requires the local launcher attestation socket"
                .to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_b64url(bytes: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn make_jwt(header: Value, payload: Value) -> Vec<u8> {
        format!(
            "{}.{}.{}",
            encode_b64url(header.to_string().as_bytes()),
            encode_b64url(payload.to_string().as_bytes()),
            encode_b64url(b"signature-bytes"),
        )
        .into_bytes()
    }

    struct AlwaysTrueVerifier;
    impl ChainVerifier for AlwaysTrueVerifier {
        fn verify_chain(&self, _backend: TeeBackend, _raw_evidence: &[u8]) -> TeeResult<bool> {
            Ok(true)
        }
    }

    #[test]
    fn azure_maa_and_gcp_jwt_parse_and_fail_closed() {
        let azure_tok = make_jwt(
            serde_json::json!({"alg": "RS256", "kid": "maa-1"}),
            serde_json::json!({
                "iss": "https://sharedeus.eus.attest.azure.net",
                "iat": 1_700_000_000u64,
                "exp": 1_700_003_600u64,
                "x-ms-attestation-type": "sevsnpvm",
                "x-ms-sevsnpvm-is-debuggable": false,
                "x-ms-sevsnpvm-guestsvn": 4,
                "x-ms-sevsnpvm-launchmeasurement": "ab".repeat(48),
                "x-ms-sevsnpvm-reportdata": "cd".repeat(64),
            }),
        );
        let azure = AzureConfidentialProvider::new();
        assert!(
            azure
                .verify_evidence(&azure_tok, &TeeEvidencePolicy::default())
                .is_err()
        );
        let ok = azure
            .verify_evidence(
                &azure_tok,
                &TeeEvidencePolicy {
                    require_crypto_chain_verified: false,
                    now_secs: Some(1_700_000_100),
                    min_svn: Some(4),
                    expected_primary_measurement: Some(vec![0xAB; 48]),
                    ..TeeEvidencePolicy::default()
                },
            )
            .expect("structural azure claims");
        assert!(!ok.crypto_chain_verified);

        let azure_verified =
            AzureConfidentialProvider::new().with_chain_verifier(Arc::new(AlwaysTrueVerifier));
        assert!(
            azure_verified
                .verify_evidence(
                    &azure_tok,
                    &TeeEvidencePolicy {
                        now_secs: Some(1_700_000_100),
                        ..TeeEvidencePolicy::default()
                    }
                )
                .is_ok()
        );

        // `alg: none` must be rejected unconditionally.
        let none_tok = make_jwt(
            serde_json::json!({"alg": "none"}),
            serde_json::json!({"iss": GCP_CONFIDENTIAL_ISSUER}),
        );
        assert!(parse_jwt_claims(&none_tok).is_err());

        // GCP Confidential Space JWT checks.
        let gcp_tok = make_jwt(
            serde_json::json!({"alg": "RS256", "kid": "gcp-1"}),
            serde_json::json!({
                "iss": GCP_CONFIDENTIAL_ISSUER,
                "iat": 1_700_000_000u64,
                "exp": 1_700_003_600u64,
                "hwmodel": "GCP_AMD_SEV_SNP",
                "swname": "CONFIDENTIAL_SPACE",
                "secboot": true,
                "dbgstat": "disabled-since-boot",
                "eat_nonce": ["nonce-42"],
                "submods": {"container": {"image_digest": "sha256:deadbeef"}}
            }),
        );
        let gcp = GcpConfidentialProvider::new();
        let m = gcp
            .verify_evidence(
                &gcp_tok,
                &TeeEvidencePolicy {
                    require_crypto_chain_verified: false,
                    now_secs: Some(1_700_000_100),
                    expected_primary_measurement: Some(b"sha256:deadbeef".to_vec()),
                    expected_report_data: Some(b"nonce-42".to_vec()),
                    ..TeeEvidencePolicy::default()
                },
            )
            .expect("valid GCP claims");
        assert!(!m.debug);
        assert!(!m.crypto_chain_verified);
    }

    #[test]
    fn decode_base64url_rejects_non_canonical_trailing_bits_and_whitespace() {
        assert_eq!(decode_base64url("AQ").unwrap(), vec![1]);
        assert_eq!(decode_base64url("AQ==").unwrap(), vec![1]);
        // Trailing bits set ('AR' encodes 0b00000001_0001 with non-zero pad bit).
        assert!(decode_base64url("AR").is_err());
        assert!(decode_base64url("A Q").is_err());
        assert!(decode_base64url("AQ\n").is_err());
    }
}
