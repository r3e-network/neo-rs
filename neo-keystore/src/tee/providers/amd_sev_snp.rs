//! AMD SEV-SNP Attestation Report provider & ABI binary parser.
//!
//! Covers AMD SEV-SNP confidential VMs on AWS EC2, Azure (`DCasv5`/`ECasv5`),
//! GCP (`N2D`/`C2D`/`N4D`), OCI, and bare-metal Milan/Genoa/Turin hosts
//! (`/dev/sev-guest`, `configfs-tsm`).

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

/// Fixed binary length of an AMD SEV-SNP attestation report per ABI spec.
pub const SEV_SNP_REPORT_LEN: usize = 1184;
const SEV_SNP_POLICY_DEBUG_BIT: u64 = 1 << 19;
const SEV_SNP_POLICY_SMT_BIT: u64 = 1 << 16;
const SEV_SNP_DEVICE_PATHS: &[&str] = &["/dev/sev-guest"];
const SEV_SNP_TSM_PROVIDERS: &[&str] = &["sev_guest"];

/// Parsed AMD SEV-SNP 1,184-byte attestation report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SevSnpReport {
    /// Report ABI version (must be `>= 2`).
    pub version: u32,
    /// Guest security version number.
    pub guest_svn: u32,
    /// Guest launch policy bitfield (bit 19 = `DEBUG`, bit 16 = `SMT`).
    pub policy: u64,
    /// Guest family ID (16 bytes).
    pub family_id: [u8; 16],
    /// Guest image ID (16 bytes).
    pub image_id: [u8; 16],
    /// VM privilege level that requested the report.
    pub vmpl: u32,
    /// Signature algorithm ID (`1` = ECDSA P-384 with SHA-384).
    pub signature_algo: u32,
    /// Current TCB version (8 bytes LE).
    pub current_tcb: u64,
    /// Guest-provided report data (64 bytes).
    pub report_data: [u8; 64],
    /// Launch measurement digest (48 bytes SHA-384).
    pub measurement: [u8; 48],
    /// Hypervisor-provided host data (32 bytes).
    pub host_data: [u8; 32],
    /// ID key digest (48 bytes).
    pub id_key_digest: [u8; 48],
    /// Author key digest (48 bytes).
    pub author_key_digest: [u8; 48],
    /// Unique chip identifier (64 bytes).
    pub chip_id: [u8; 64],
}

impl SevSnpReport {
    /// Whether the guest `DEBUG` policy bit (bit 19) is enabled.
    #[must_use]
    pub const fn is_debug(&self) -> bool {
        (self.policy & SEV_SNP_POLICY_DEBUG_BIT) != 0
    }

    /// Whether SMT (hyperthreading) is allowed by the guest policy (bit 16).
    #[must_use]
    pub const fn is_smt_allowed(&self) -> bool {
        (self.policy & SEV_SNP_POLICY_SMT_BIT) != 0
    }
}

/// Strictly parses an AMD SEV-SNP 1,184-byte attestation report (structural
/// validation only; does NOT verify the AMD VCEK/ASK/ARK signature chain).
pub fn parse_sev_snp_report(report: &[u8]) -> TeeResult<SevSnpReport> {
    if report.len() != SEV_SNP_REPORT_LEN {
        return Err(TeeError::AttestationFailed(format!(
            "invalid AMD SEV-SNP report length {} (expected {SEV_SNP_REPORT_LEN})",
            report.len()
        )));
    }
    let version = u32::from_le_bytes(report[0..4].try_into().unwrap());
    if version < 2 {
        return Err(TeeError::AttestationFailed(format!(
            "unsupported AMD SEV-SNP report version {version} (expected >= 2)"
        )));
    }
    // Signature occupies bytes 672..1184 (512 bytes); reject all-zero unsigned reports.
    if report[672..1184].iter().all(|&b| b == 0) {
        return Err(TeeError::AttestationFailed(
            "AMD SEV-SNP report has an empty (all-zero) signature field".to_string(),
        ));
    }

    let copy16 = |off: usize| -> [u8; 16] { report[off..off + 16].try_into().unwrap() };
    let copy32 = |off: usize| -> [u8; 32] { report[off..off + 32].try_into().unwrap() };
    let copy48 = |off: usize| -> [u8; 48] { report[off..off + 48].try_into().unwrap() };
    let copy64 = |off: usize| -> [u8; 64] { report[off..off + 64].try_into().unwrap() };

    Ok(SevSnpReport {
        version,
        guest_svn: u32::from_le_bytes(report[4..8].try_into().unwrap()),
        policy: u64::from_le_bytes(report[8..16].try_into().unwrap()),
        family_id: copy16(16),
        image_id: copy16(32),
        vmpl: u32::from_le_bytes(report[48..52].try_into().unwrap()),
        signature_algo: u32::from_le_bytes(report[52..56].try_into().unwrap()),
        current_tcb: u64::from_le_bytes(report[56..64].try_into().unwrap()),
        report_data: copy64(80),
        measurement: copy48(144),
        host_data: copy32(192),
        id_key_digest: copy48(224),
        author_key_digest: copy48(272),
        chip_id: copy64(416),
    })
}

/// AMD SEV-SNP confidential VM provider.
pub struct AmdSevSnpProvider {
    chain_verifier: Option<Arc<dyn ChainVerifier>>,
}

impl std::fmt::Debug for AmdSevSnpProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AmdSevSnpProvider")
            .field("has_chain_verifier", &self.chain_verifier.is_some())
            .finish()
    }
}

impl Default for AmdSevSnpProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl AmdSevSnpProvider {
    /// Creates an AMD SEV-SNP provider without a bundled VCEK/ASK/ARK chain verifier.
    #[must_use]
    pub fn new() -> Self {
        Self {
            chain_verifier: None,
        }
    }

    /// Attaches a real AMD VCEK / ASK / ARK cryptographic chain verifier.
    #[must_use]
    pub fn with_chain_verifier(mut self, verifier: Arc<dyn ChainVerifier>) -> Self {
        self.chain_verifier = Some(verifier);
        self
    }
}

impl TeeProvider for AmdSevSnpProvider {
    fn backend(&self) -> TeeBackend {
        TeeBackend::AmdSevSnp
    }

    fn capabilities(&self) -> TeeCapabilities {
        let tsm = super::configfs_tsm::has_provider(SEV_SNP_TSM_PROVIDERS);
        let mut probed_paths: Vec<String> = SEV_SNP_DEVICE_PATHS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        probed_paths.push(super::configfs_tsm::TSM_REPORT_ROOT.to_string());
        TeeCapabilities {
            backend: TeeBackend::AmdSevSnp,
            security_tier: SecurityTier::HardwareConfidentialVm,
            supported_clouds: TeeBackend::AmdSevSnp.supported_clouds().to_vec(),
            hardware_attested_capable: true,
            device_detected: any_path_exists(SEV_SNP_DEVICE_PATHS) || tsm,
            supports_fresh_quote: tsm,
            probed_paths,
            notes: "SNP 1184-byte ABI parser ready; attach an AMD VCEK/ASK/ARK ChainVerifier and \
                    /dev/sev-guest sidecar for live attestation and KMS key release"
                .to_string(),
        }
    }

    fn is_available(&self) -> bool {
        any_path_exists(SEV_SNP_DEVICE_PATHS)
            || super::configfs_tsm::has_provider(SEV_SNP_TSM_PROVIDERS)
    }

    fn derive_sealing_key(&self, _sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>> {
        Err(TeeError::FeatureNotEnabled(
            "AMD SEV-SNP sealing requires MSG_KEY_REQ (/dev/sev-guest) or attestation-bound KMS \
             key release (refusing host-only derivation)"
                .to_string(),
        ))
    }

    fn verify_evidence(
        &self,
        evidence: &[u8],
        policy: &TeeEvidencePolicy,
    ) -> TeeResult<TeeMeasurement> {
        let parsed = parse_sev_snp_report(evidence)?;
        let crypto_chain_verified = match &self.chain_verifier {
            Some(v) => v.verify_chain(TeeBackend::AmdSevSnp, evidence)?,
            None => false,
        };
        let mut secondary = BTreeMap::new();
        secondary.insert("host_data".to_string(), parsed.host_data.to_vec());
        secondary.insert("id_key_digest".to_string(), parsed.id_key_digest.to_vec());
        secondary.insert(
            "author_key_digest".to_string(),
            parsed.author_key_digest.to_vec(),
        );
        secondary.insert("chip_id".to_string(), parsed.chip_id.to_vec());
        secondary.insert("family_id".to_string(), parsed.family_id.to_vec());
        secondary.insert("image_id".to_string(), parsed.image_id.to_vec());
        let mut claims = BTreeMap::new();
        claims.insert("version".to_string(), parsed.version.to_string());
        claims.insert("vmpl".to_string(), parsed.vmpl.to_string());
        claims.insert(
            "smt_allowed".to_string(),
            parsed.is_smt_allowed().to_string(),
        );
        claims.insert(
            "current_tcb".to_string(),
            format!("{:#x}", parsed.current_tcb),
        );
        claims.insert(
            "signature_algo".to_string(),
            parsed.signature_algo.to_string(),
        );
        let measurement = TeeMeasurement {
            backend: TeeBackend::AmdSevSnp,
            security_tier: SecurityTier::HardwareConfidentialVm,
            report_data: parsed.report_data.to_vec(),
            primary_measurement: parsed.measurement.to_vec(),
            secondary_measurements: secondary,
            debug: parsed.is_debug(),
            svn: Some(u64::from(parsed.guest_svn)),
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
        super::configfs_tsm::ensure_provider(&tsm, SEV_SNP_TSM_PROVIDERS)?;
        let policy = TeeEvidencePolicy {
            allowed_backends: vec![TeeBackend::AmdSevSnp],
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

    fn sample_snp_report(debug: bool, measurement_byte: u8, host_byte: u8) -> Vec<u8> {
        let mut r = vec![0u8; SEV_SNP_REPORT_LEN];
        r[0..4].copy_from_slice(&2u32.to_le_bytes()); // version 2
        r[4..8].copy_from_slice(&5u32.to_le_bytes()); // guest_svn 5
        let policy = if debug {
            SEV_SNP_POLICY_DEBUG_BIT
        } else {
            0u64
        };
        r[8..16].copy_from_slice(&policy.to_le_bytes());
        r[52..56].copy_from_slice(&1u32.to_le_bytes()); // ECDSA P-384
        r[80..144].fill(0x33); // report_data
        r[144..192].fill(measurement_byte); // measurement
        r[192..224].fill(host_byte); // host_data
        r[416..480].fill(0x77); // chip_id
        r[672..1184].fill(0x99); // non-zero signature
        r
    }

    #[test]
    fn sev_snp_report_parses_and_enforces_debug_and_chain_gates() {
        let raw = sample_snp_report(false, 0x44, 0x55);
        let provider = AmdSevSnpProvider::new();
        // Default strict policy rejects unverified signature chain.
        assert!(
            provider
                .verify_evidence(&raw, &TeeEvidencePolicy::default())
                .is_err()
        );

        let mut policy = TeeEvidencePolicy {
            require_crypto_chain_verified: false,
            expected_primary_measurement: Some(vec![0x44; 48]),
            expected_report_data: Some(vec![0x33; 64]),
            min_svn: Some(5),
            ..TeeEvidencePolicy::default()
        };
        policy
            .expected_secondary_measurements
            .insert("host_data".to_string(), vec![0x55; 32]);
        let m = provider
            .verify_evidence(&raw, &policy)
            .expect("valid SNP report");
        assert!(!m.debug);
        assert!(!m.crypto_chain_verified);

        let dbg = sample_snp_report(true, 0x44, 0x55);
        assert!(provider.verify_evidence(&dbg, &policy).is_err());

        let mut unsigned = raw.clone();
        unsigned[672..1184].fill(0);
        assert!(parse_sev_snp_report(&unsigned).is_err());
        assert!(parse_sev_snp_report(&raw[..100]).is_err());
    }
}
