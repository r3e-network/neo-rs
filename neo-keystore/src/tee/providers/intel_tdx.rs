//! Intel TDX (Trust Domain Extensions) Quote v4 provider & binary parser.
//!
//! Covers Intel TDX confidential VMs on Azure (`DCedsv5`/`ECedsv5`), GCP (`C3`),
//! Alibaba Cloud TDX ECS, and bare-metal TDX hosts (`/dev/tdx_guest`,
//! `/dev/tdx-guest`, `configfs-tsm`).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use zeroize::Zeroizing;

use super::{
    ChainVerifier, SecurityTier, TeeBackend, TeeCapabilities, TeeEvidencePolicy, TeeMeasurement,
    TeeProvider, any_path_exists,
};
use crate::tee::error::{TeeError, TeeResult};

const TDX_QUOTE_VERSION_4: u16 = 4;
const TDX_TEE_TYPE: u32 = 0x0000_0081;
const TDX_HEADER_LEN: usize = 48;
const TDX_TD10_BODY_LEN: usize = 584;
const TDX_MIN_QUOTE_LEN: usize = TDX_HEADER_LEN + TDX_TD10_BODY_LEN + 4;
const TDX_DEVICE_PATHS: &[&str] = &["/dev/tdx_guest", "/dev/tdx-guest"];
const TDX_TSM_PROVIDERS: &[&str] = &["tdx_guest"];

/// Parsed Intel TDX Quote v4 (TD10 report body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdxQuoteV4 {
    /// Quote format version (must be `4`).
    pub version: u16,
    /// Attestation key type (`2` = ECDSA-256-with-P-256).
    pub attestation_key_type: u16,
    /// TEE type (`0x0000_0081` for TDX).
    pub tee_type: u32,
    /// TDX module TCB SVN (16 bytes).
    pub tee_tcb_svn: [u8; 16],
    /// Measurement of the TDX module (`MRSEAM`, 48 bytes).
    pub mr_seam: [u8; 48],
    /// Signer measurement of the TDX module (`MRSIGNERSEAM`, 48 bytes).
    pub mr_signer_seam: [u8; 48],
    /// TD attributes (8 bytes; bit 0 = `DEBUG`).
    pub td_attributes: [u8; 8],
    /// Measurement of initial TD memory contents (`MRTD`, 48 bytes).
    pub mr_td: [u8; 48],
    /// TD config ID (`MRCONFIGID`, 48 bytes).
    pub mr_config_id: [u8; 48],
    /// TD owner (`MROWNER`, 48 bytes).
    pub mr_owner: [u8; 48],
    /// Runtime extendable measurement registers (`RTMR[0..4]`, 48 bytes each).
    pub rtmr: [[u8; 48]; 4],
    /// Guest-provided report data bound into the TD report (64 bytes).
    pub report_data: [u8; 64],
    /// Signature payload length declared after the body.
    pub signature_data_len: u32,
}

impl TdxQuoteV4 {
    /// Whether the TD `DEBUG` attribute bit (`td_attributes[0] & 0x01`) is set.
    #[must_use]
    pub const fn is_debug(&self) -> bool {
        (self.td_attributes[0] & 0x01) != 0
    }
}

/// Strictly parses an Intel TDX Quote v4 byte buffer (structural validation only;
/// does NOT verify the Intel PCK/DCAP certificate chain by itself).
pub fn parse_tdx_quote_v4(quote: &[u8]) -> TeeResult<TdxQuoteV4> {
    if quote.len() < TDX_MIN_QUOTE_LEN {
        return Err(TeeError::AttestationFailed(format!(
            "TDX quote too short: {} bytes (minimum {TDX_MIN_QUOTE_LEN})",
            quote.len()
        )));
    }
    let version = u16::from_le_bytes([quote[0], quote[1]]);
    if version != TDX_QUOTE_VERSION_4 {
        return Err(TeeError::AttestationFailed(format!(
            "unsupported TDX quote version {version} (expected {TDX_QUOTE_VERSION_4})"
        )));
    }
    let attestation_key_type = u16::from_le_bytes([quote[2], quote[3]]);
    let tee_type = u32::from_le_bytes([quote[4], quote[5], quote[6], quote[7]]);
    if tee_type != TDX_TEE_TYPE {
        return Err(TeeError::AttestationFailed(format!(
            "invalid TDX quote tee_type {tee_type:#x} (expected {TDX_TEE_TYPE:#x})"
        )));
    }

    let body = &quote[TDX_HEADER_LEN..TDX_HEADER_LEN + TDX_TD10_BODY_LEN];
    let copy16 = |off: usize| -> [u8; 16] { body[off..off + 16].try_into().unwrap() };
    let copy48 = |off: usize| -> [u8; 48] { body[off..off + 48].try_into().unwrap() };
    let copy64 = |off: usize| -> [u8; 64] { body[off..off + 64].try_into().unwrap() };
    let copy8 = |off: usize| -> [u8; 8] { body[off..off + 8].try_into().unwrap() };

    let sig_len_off = TDX_HEADER_LEN + TDX_TD10_BODY_LEN;
    let signature_data_len =
        u32::from_le_bytes(quote[sig_len_off..sig_len_off + 4].try_into().unwrap());
    let trailing = quote.len() - (sig_len_off + 4);
    if signature_data_len == 0 || (signature_data_len as usize) > trailing {
        return Err(TeeError::AttestationFailed(format!(
            "invalid TDX quote signature_data_len {signature_data_len} (trailing {trailing} bytes)"
        )));
    }

    // Offsets per Intel TDX DCAP Quote Format v4 (TD10 Quote Body, 584 bytes):
    // 0..16   tee_tcb_svn
    // 16..64  mr_seam
    // 64..112 mr_signer_seam
    // 112..120 seam_attributes
    // 120..128 td_attributes
    // 128..136 xfam
    // 136..184 mr_td
    // 184..232 mr_config_id
    // 232..280 mr_owner
    // 280..328 mr_owner_config
    // 328..520 rtmr[0..4]
    // 520..584 report_data
    Ok(TdxQuoteV4 {
        version,
        attestation_key_type,
        tee_type,
        tee_tcb_svn: copy16(0),
        mr_seam: copy48(16),
        mr_signer_seam: copy48(64),
        td_attributes: copy8(120),
        mr_td: copy48(136),
        mr_config_id: copy48(184),
        mr_owner: copy48(232),
        rtmr: [copy48(328), copy48(376), copy48(424), copy48(472)],
        report_data: copy64(520),
        signature_data_len,
    })
}

/// Intel TDX confidential VM provider.
pub struct IntelTdxProvider {
    chain_verifier: Option<Arc<dyn ChainVerifier>>,
}

impl std::fmt::Debug for IntelTdxProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntelTdxProvider")
            .field("has_chain_verifier", &self.chain_verifier.is_some())
            .finish()
    }
}

impl Default for IntelTdxProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl IntelTdxProvider {
    /// Creates an Intel TDX provider without a bundled DCAP/PCCS chain verifier.
    #[must_use]
    pub fn new() -> Self {
        Self {
            chain_verifier: None,
        }
    }

    /// Attaches a real Intel DCAP / PCCS signature-chain verifier.
    #[must_use]
    pub fn with_chain_verifier(mut self, verifier: Arc<dyn ChainVerifier>) -> Self {
        self.chain_verifier = Some(verifier);
        self
    }
}

impl TeeProvider for IntelTdxProvider {
    fn backend(&self) -> TeeBackend {
        TeeBackend::IntelTdx
    }

    fn capabilities(&self) -> TeeCapabilities {
        let tsm = super::configfs_tsm::has_provider(TDX_TSM_PROVIDERS);
        let mut probed_paths: Vec<String> =
            TDX_DEVICE_PATHS.iter().map(|s| (*s).to_string()).collect();
        probed_paths.push(super::configfs_tsm::TSM_REPORT_ROOT.to_string());
        TeeCapabilities {
            backend: TeeBackend::IntelTdx,
            security_tier: SecurityTier::HardwareConfidentialVm,
            supported_clouds: TeeBackend::IntelTdx.supported_clouds().to_vec(),
            hardware_attested_capable: true,
            device_detected: any_path_exists(TDX_DEVICE_PATHS) || tsm,
            supports_fresh_quote: tsm,
            probed_paths,
            notes: "TD Quote v4 parser ready; attach an Intel DCAP/PCCS ChainVerifier (or \
                    cloud MAA/OIDC verifier) and TDX guest sidecar for live quotes and sealing"
                .to_string(),
        }
    }

    fn is_available(&self) -> bool {
        any_path_exists(TDX_DEVICE_PATHS) || super::configfs_tsm::has_provider(TDX_TSM_PROVIDERS)
    }

    fn derive_sealing_key(&self, _sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>> {
        Err(TeeError::FeatureNotEnabled(
            "Intel TDX sealing requires a KMS/key-broker release bound to a verified TD Quote v4 \
             or an operator-provisioned encrypted disk key (refusing host-only derivation)"
                .to_string(),
        ))
    }

    fn verify_evidence(
        &self,
        evidence: &[u8],
        policy: &TeeEvidencePolicy,
    ) -> TeeResult<TeeMeasurement> {
        let parsed = parse_tdx_quote_v4(evidence)?;
        let crypto_chain_verified = match &self.chain_verifier {
            Some(v) => v.verify_chain(TeeBackend::IntelTdx, evidence)?,
            None => false,
        };
        let mut secondary = BTreeMap::new();
        secondary.insert("mr_seam".to_string(), parsed.mr_seam.to_vec());
        secondary.insert("mr_signer_seam".to_string(), parsed.mr_signer_seam.to_vec());
        secondary.insert("mr_config_id".to_string(), parsed.mr_config_id.to_vec());
        secondary.insert("mr_owner".to_string(), parsed.mr_owner.to_vec());
        for (i, reg) in parsed.rtmr.iter().enumerate() {
            secondary.insert(format!("rtmr{i}"), reg.to_vec());
        }
        let mut claims = BTreeMap::new();
        claims.insert(
            "attestation_key_type".to_string(),
            parsed.attestation_key_type.to_string(),
        );
        claims.insert(
            "tee_tcb_svn_hex".to_string(),
            neo_cryptography::Hex::encode(parsed.tee_tcb_svn),
        );
        let measurement = TeeMeasurement {
            backend: TeeBackend::IntelTdx,
            security_tier: SecurityTier::HardwareConfidentialVm,
            report_data: parsed.report_data.to_vec(),
            primary_measurement: parsed.mr_td.to_vec(),
            secondary_measurements: secondary,
            debug: parsed.is_debug(),
            svn: Some(u64::from(parsed.tee_tcb_svn[0])),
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
        super::configfs_tsm::ensure_provider(&tsm, TDX_TSM_PROVIDERS)?;
        let policy = TeeEvidencePolicy {
            allowed_backends: vec![TeeBackend::IntelTdx],
            // Fail closed: never downgrade cryptographic chain verification when no verifier is attached.
            require_crypto_chain_verified: true,
            expected_report_data: Some(report_data.to_vec()),
            ..TeeEvidencePolicy::default()
        };
        let mut measurement = self.verify_evidence(&tsm.outblob, &policy)?;
        measurement.aux_blob = tsm.auxblob;
        Ok(measurement)
    }

    fn init_ephemeral_session_key(&self) -> TeeResult<super::EphemeralSessionBinding> {
        super::bind_ephemeral_session_key(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tdx_quote(debug: bool, mr_td_byte: u8, report_byte: u8) -> Vec<u8> {
        let mut buf = vec![0u8; TDX_MIN_QUOTE_LEN + 64];
        buf[0..2].copy_from_slice(&4u16.to_le_bytes());
        buf[2..4].copy_from_slice(&2u16.to_le_bytes());
        buf[4..8].copy_from_slice(&TDX_TEE_TYPE.to_le_bytes());
        let body = TDX_HEADER_LEN;
        buf[body] = 3; // tee_tcb_svn[0]
        if debug {
            buf[body + 120] = 0x01;
        }
        buf[body + 136..body + 184].fill(mr_td_byte);
        buf[body + 328..body + 376].fill(0xAA); // rtmr0
        buf[body + 520..body + 584].fill(report_byte);
        let sig_len_off = body + TDX_TD10_BODY_LEN;
        buf[sig_len_off..sig_len_off + 4].copy_from_slice(&64u32.to_le_bytes());
        buf[sig_len_off + 4..].fill(0x55);
        buf
    }

    #[test]
    fn tdx_quote_v4_parses_and_enforces_fail_closed_policy() {
        let q = sample_tdx_quote(false, 0x11, 0x22);
        let provider = IntelTdxProvider::new();

        // Default strict policy rejects because no ChainVerifier is attached.
        assert!(
            provider
                .verify_evidence(&q, &TeeEvidencePolicy::default())
                .is_err()
        );

        // Structural inspection policy passes and checks MRTD / RTMR0 / report_data.
        let mut policy = TeeEvidencePolicy {
            require_crypto_chain_verified: false,
            expected_primary_measurement: Some(vec![0x11; 48]),
            expected_report_data: Some(vec![0x22; 64]),
            min_svn: Some(3),
            ..TeeEvidencePolicy::default()
        };
        policy
            .expected_secondary_measurements
            .insert("rtmr0".to_string(), vec![0xAA; 48]);
        let m = provider
            .verify_evidence(&q, &policy)
            .expect("valid TDX quote");
        assert!(!m.crypto_chain_verified);
        assert!(!m.debug);

        // Debug quote is rejected by default.
        let dbg_q = sample_tdx_quote(true, 0x11, 0x22);
        assert!(provider.verify_evidence(&dbg_q, &policy).is_err());

        // Wrong TEE type or truncated buffer fails closed.
        let mut bad = q.clone();
        bad[4] = 0x00;
        assert!(parse_tdx_quote_v4(&bad).is_err());
        assert!(parse_tdx_quote_v4(&q[..100]).is_err());
    }
}
