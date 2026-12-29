//! Multi-platform Trusted Execution Environment (TEE) provider framework.
//!
//! Unifies hardware enclaves, major cloud confidential-computing platforms,
//! and an explicitly labeled software-based TEE behind a single fail-closed
//! [`TeeProvider`] trait and [`TeeEvidencePolicy`] verification gate:
//!
//! | Backend | Clouds / Ecosystems | Attestation Format |
//! | :--- | :--- | :--- |
//! | [`TeeBackend::IntelSgx`] | Bare metal, Azure DCsv2/DCsv3, Alibaba Cloud g7t/r7t | Intel DCAP Quote (`MRENCLAVE`/`MRSIGNER`) |
//! | [`TeeBackend::IntelTdx`] | Azure DCedsv5/ECedsv5, GCP C3, Alibaba Cloud TDX, bare metal | Intel TD Quote v4 (`MRTD`/`RTMR0..3`) |
//! | [`TeeBackend::AmdSevSnp`] | AWS EC2, Azure DCasv5/ECasv5, GCP N2D/C2D/N4D, OCI | AMD SNP 1184-byte report (`measurement`/`host_data`) |
//! | [`TeeBackend::AwsNitro`] | AWS Nitro Enclaves (`/dev/nsm`) | COSE_Sign1 CBOR document (`PCR0..PCR15`, SHA-384) |
//! | [`TeeBackend::AzureConfidential`] | Azure Confidential VM / Containers (MAA) | Microsoft Azure Attestation JWT claims |
//! | [`TeeBackend::GcpConfidential`] | GCP Confidential VM / Confidential Space | Google Confidential Space OIDC JWT claims |
//! | [`TeeBackend::ArmCca`] | ARM64 Confidential Compute (Realm / `configfs-tsm`) | CCA Realm token measurements (`RIM`/`REM0..3`) |
//! | [`TeeBackend::Software`] | Any OS (dev, edge, CI, non-TEE hosts) | Honest software-only HMAC token (`SecurityTier::Software`) |
//!
//! # Security & Honesty Guarantees
//!
//! 1. **No silent downgrade**: [`TeeProviderRegistry::select_auto`] chooses
//!    only hardware-capable backends unless the caller explicitly sets
//!    `allow_software = true`.
//! 2. **No fake hardware attestation**: structural/claims parsers set
//!    `crypto_chain_verified = false` until a real root-of-trust verifier
//!    (Intel DCAP/PCCS, AMD VCEK/ARK/ASK, AWS Nitro Root CA, Azure MAA JWKS,
//!    GCP OIDC JWKS, ARM CCA HES) verifies the cryptographic signature chain.
//!    [`TeeEvidencePolicy::default`] sets both `require_hardware = true` and
//!    `require_crypto_chain_verified = true`, failing closed against unverified
//!    evidence or software TEEs.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::tee::error::{TeeError, TeeResult};

pub mod amd_sev_snp;
pub mod arm_cca;
pub mod aws_nitro;
pub mod chain_verifier;
pub mod cloud_jwt;
pub mod configfs_tsm;
pub mod intel_sgx;
pub mod intel_tdx;
pub mod software;

pub use amd_sev_snp::{AmdSevSnpProvider, SevSnpReport, parse_sev_snp_report};
pub use arm_cca::{ArmCcaProvider, ArmCcaToken, parse_arm_cca_token};
pub use aws_nitro::{AwsNitroProvider, NitroAttestationDoc, parse_nitro_cose_sign1};
pub use chain_verifier::{
    AmdSevSnpChainVerifier, AwsNitroChainVerifier, IntelSgxDcapVerifier, IntelTdxDcapVerifier,
    verify_p256_chain_pinned, verify_p384_chain_pinned,
};
pub use cloud_jwt::{
    AzureConfidentialProvider, GcpConfidentialProvider, JwtAttestationClaims, parse_jwt_claims,
};
pub use configfs_tsm::{TSM_REPORT_ROOT, TsmReport, request_tsm_report};
pub use intel_sgx::IntelSgxProvider;
pub use intel_tdx::{IntelTdxProvider, TdxQuoteV4, parse_tdx_quote_v4};
pub use software::SoftwareTeeProvider;

/// Supported TEE backend identifiers.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TeeBackend {
    /// Intel SGX enclave (default for strict hardware compatibility).
    #[default]
    IntelSgx,
    /// Intel Trust Domain Extensions (TDX) confidential VM.
    IntelTdx,
    /// AMD SEV-SNP confidential VM.
    AmdSevSnp,
    /// AWS Nitro Enclaves (`/dev/nsm`).
    AwsNitro,
    /// Microsoft Azure Confidential Computing / Azure Attestation (MAA).
    AzureConfidential,
    /// Google Cloud Confidential VM / Confidential Space.
    GcpConfidential,
    /// ARM Confidential Compute Architecture (Realm / CCA).
    ArmCca,
    /// Explicitly labeled software-based TEE (OS page-locking + ACLs + rollback floor).
    Software,
}

impl TeeBackend {
    /// Every supported backend in descending hardware-isolation preference order.
    pub const ALL: [Self; 8] = [
        Self::IntelSgx,
        Self::AwsNitro,
        Self::IntelTdx,
        Self::AmdSevSnp,
        Self::AzureConfidential,
        Self::GcpConfidential,
        Self::ArmCca,
        Self::Software,
    ];

    /// Canonical snake_case identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IntelSgx => "intel_sgx",
            Self::IntelTdx => "intel_tdx",
            Self::AmdSevSnp => "amd_sev_snp",
            Self::AwsNitro => "aws_nitro",
            Self::AzureConfidential => "azure_confidential",
            Self::GcpConfidential => "gcp_confidential",
            Self::ArmCca => "arm_cca",
            Self::Software => "software",
        }
    }

    /// Assurance tier of this backend.
    #[must_use]
    pub const fn security_tier(self) -> SecurityTier {
        match self {
            Self::IntelSgx | Self::AwsNitro => SecurityTier::HardwareEnclave,
            Self::IntelTdx
            | Self::AmdSevSnp
            | Self::AzureConfidential
            | Self::GcpConfidential
            | Self::ArmCca => SecurityTier::HardwareConfidentialVm,
            Self::Software => SecurityTier::Software,
        }
    }

    /// Cloud ecosystems where this backend is commonly deployed.
    #[must_use]
    pub const fn supported_clouds(self) -> &'static [CloudPlatform] {
        match self {
            Self::IntelSgx => &[
                CloudPlatform::BareMetal,
                CloudPlatform::Azure,
                CloudPlatform::Alibaba,
            ],
            Self::IntelTdx => &[
                CloudPlatform::BareMetal,
                CloudPlatform::Azure,
                CloudPlatform::Gcp,
                CloudPlatform::Alibaba,
            ],
            Self::AmdSevSnp => &[
                CloudPlatform::BareMetal,
                CloudPlatform::Aws,
                CloudPlatform::Azure,
                CloudPlatform::Gcp,
                CloudPlatform::Oracle,
            ],
            Self::AwsNitro => &[CloudPlatform::Aws],
            Self::AzureConfidential => &[CloudPlatform::Azure],
            Self::GcpConfidential => &[CloudPlatform::Gcp],
            Self::ArmCca => &[
                CloudPlatform::BareMetal,
                CloudPlatform::Aws,
                CloudPlatform::Oracle,
            ],
            Self::Software => &[CloudPlatform::LocalSoftware],
        }
    }

    /// Whether this backend represents a hardware-rooted TEE (never true for `Software`).
    #[must_use]
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }
}

impl fmt::Display for TeeBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TeeBackend {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "intel_sgx" | "intel-sgx" | "sgx" => Ok(Self::IntelSgx),
            "intel_tdx" | "intel-tdx" | "tdx" => Ok(Self::IntelTdx),
            "amd_sev_snp" | "amd-sev-snp" | "sev_snp" | "sev-snp" | "snp" => Ok(Self::AmdSevSnp),
            "aws_nitro" | "aws-nitro" | "nitro" => Ok(Self::AwsNitro),
            "azure_confidential" | "azure-confidential" | "azure_maa" | "azure-maa" | "azure" => {
                Ok(Self::AzureConfidential)
            }
            "gcp_confidential" | "gcp-confidential" | "gcp_space" | "gcp-space" | "gcp" => {
                Ok(Self::GcpConfidential)
            }
            "arm_cca" | "arm-cca" | "cca" | "realm" => Ok(Self::ArmCca),
            "software" | "sw" | "soft_tee" | "soft-tee" => Ok(Self::Software),
            other => Err(format!(
                "unknown TEE backend '{other}' (expected one of: intel_sgx, intel_tdx, \
                 amd_sev_snp, aws_nitro, azure_confidential, gcp_confidential, arm_cca, software)"
            )),
        }
    }
}

/// Cloud or hosting environment associated with a TEE backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudPlatform {
    /// On-premise or colocation bare-metal host.
    BareMetal,
    /// Amazon Web Services.
    Aws,
    /// Microsoft Azure.
    Azure,
    /// Google Cloud Platform.
    Gcp,
    /// Alibaba Cloud.
    Alibaba,
    /// Oracle Cloud Infrastructure.
    Oracle,
    /// Software-only local runtime (no hardware isolation).
    LocalSoftware,
}

/// Assurance tier reported honestly to callers, verifiers, and operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityTier {
    /// Process/enclave hardware isolation (Intel SGX, AWS Nitro Enclaves).
    HardwareEnclave,
    /// Hardware-isolated Confidential VM (Intel TDX, AMD SEV-SNP, Azure MAA, GCP, ARM CCA).
    HardwareConfidentialVm,
    /// Software-only isolation (OS page-locking, ACLs, rollback floor; NO hardware root of trust).
    Software,
}

impl SecurityTier {
    /// Returns `true` only for hardware-backed TEE tiers.
    #[must_use]
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }
}

/// Capability and probe snapshot for one [`TeeProvider`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeeCapabilities {
    /// Backend identifier.
    pub backend: TeeBackend,
    /// Honest assurance tier.
    pub security_tier: SecurityTier,
    /// Supported cloud ecosystems.
    pub supported_clouds: Vec<CloudPlatform>,
    /// Whether this backend is capable of producing hardware-rooted attestation.
    pub hardware_attested_capable: bool,
    /// Whether the backing device node or runtime prerequisite was detected locally.
    pub device_detected: bool,
    /// Whether fresh per-request attestation can be generated in the current build.
    pub supports_fresh_quote: bool,
    /// Well-known device or kernel interface paths probed for this backend.
    pub probed_paths: Vec<String>,
    /// Honest operational notes (limitations, required sidecars, chain verifiers).
    pub notes: String,
}

/// Normalized, backend-agnostic attestation measurement record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeeMeasurement {
    /// Producing TEE backend.
    pub backend: TeeBackend,
    /// Assurance tier of `backend`.
    pub security_tier: SecurityTier,
    /// User-supplied nonce / report data bound into the evidence (typically 64 bytes).
    pub report_data: Vec<u8>,
    /// Primary code/enclave/VM measurement (`MRENCLAVE`, `MRTD`, SNP `measurement`,
    /// Nitro `PCR0`, CCA `RIM`, cloud image digest, or software binary digest).
    pub primary_measurement: Vec<u8>,
    /// Named secondary measurements (`mrsigner`, `rtmr0..3`, `pcr1..15`, `host_data`,
    /// `chip_id`, `rem0..3`, etc.).
    pub secondary_measurements: BTreeMap<String, Vec<u8>>,
    /// Whether debug inspection was enabled on the attested environment.
    pub debug: bool,
    /// Security version number if defined by the backend.
    pub svn: Option<u64>,
    /// Whether the evidence's signature chain was **cryptographically verified**
    /// against the hardware/cloud vendor root of trust.
    ///
    /// Always `false` for structural/claim-only parsers and for [`TeeBackend::Software`].
    pub crypto_chain_verified: bool,
    /// Optional attestation timestamp in Unix seconds.
    pub timestamp_secs: Option<u64>,
    /// Raw vendor attestation evidence bytes (e.g. Quote/Report/COSE/JWT) retained
    /// verbatim so remote verifiers can cryptographically re-verify them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_evidence: Option<Vec<u8>>,
    /// Optional auxiliary certificate chain blob returned by `configfs-tsm` (`auxblob`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aux_blob: Option<Vec<u8>>,
    /// Non-binary platform metadata claims (issuer, compliance, OS protections, etc.).
    pub platform_claims: BTreeMap<String, String>,
}

/// Verification policy applied uniformly across every [`TeeProvider`].
///
/// Defaults are strictly **fail-closed**: hardware TEE required, vendor
/// cryptographic chain verification required, debug mode rejected.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeeEvidencePolicy {
    /// Optional allow-list of acceptable backends (empty = any matching `require_hardware`).
    pub allowed_backends: Vec<TeeBackend>,
    /// Reject [`SecurityTier::Software`] evidence when `true`.
    pub require_hardware: bool,
    /// Reject evidence whose `crypto_chain_verified` flag is `false`.
    pub require_crypto_chain_verified: bool,
    /// Permit debug-mode enclaves/VMs when `true`.
    pub allow_debug: bool,
    /// Pin expected primary measurement bytes (`MRENCLAVE`/`MRTD`/`measurement`/`PCR0`/`RIM`).
    pub expected_primary_measurement: Option<Vec<u8>>,
    /// Pin expected secondary measurement entries by canonical name.
    pub expected_secondary_measurements: BTreeMap<String, Vec<u8>>,
    /// Pin expected `report_data` / nonce / user_data bytes.
    pub expected_report_data: Option<Vec<u8>>,
    /// Minimum acceptable security version number (`svn`).
    pub min_svn: Option<u64>,
    /// Optional maximum age in seconds relative to `now_secs`.
    pub max_age_secs: Option<u64>,
    /// Evaluation reference timestamp in Unix seconds (used with `max_age_secs`).
    pub now_secs: Option<u64>,
}

impl Default for TeeEvidencePolicy {
    fn default() -> Self {
        Self {
            allowed_backends: Vec::new(),
            require_hardware: true,
            require_crypto_chain_verified: true,
            allow_debug: false,
            expected_primary_measurement: None,
            expected_secondary_measurements: BTreeMap::new(),
            expected_report_data: None,
            min_svn: None,
            max_age_secs: None,
            now_secs: None,
        }
    }
}

impl TeeEvidencePolicy {
    /// Evaluates a normalized [`TeeMeasurement`] against this policy, failing closed
    /// on the first violated constraint.
    pub fn check(&self, m: &TeeMeasurement) -> TeeResult<()> {
        if !self.allowed_backends.is_empty() && !self.allowed_backends.contains(&m.backend) {
            return Err(TeeError::AttestationFailed(format!(
                "TEE backend '{}' is not in allowed_backends",
                m.backend
            )));
        }
        if self.require_hardware && !m.security_tier.is_hardware() {
            return Err(TeeError::AttestationFailed(format!(
                "policy requires a hardware TEE, but evidence came from software backend '{}'",
                m.backend
            )));
        }
        if self.require_crypto_chain_verified && !m.crypto_chain_verified {
            return Err(TeeError::AttestationFailed(format!(
                "TEE evidence from '{}' was parsed structurally but its cryptographic \
                 vendor certificate/signature chain is NOT verified",
                m.backend
            )));
        }
        if m.debug && !self.allow_debug {
            return Err(TeeError::AttestationFailed(format!(
                "debug-mode TEE evidence from '{}' is rejected by policy",
                m.backend
            )));
        }
        if let Some(expected) = &self.expected_primary_measurement
            && m.primary_measurement != *expected
        {
            return Err(TeeError::AttestationFailed(format!(
                "primary measurement mismatch for backend '{}'",
                m.backend
            )));
        }
        for (name, expected) in &self.expected_secondary_measurements {
            match m.secondary_measurements.get(name) {
                Some(actual) if actual == expected => {}
                Some(_) => {
                    return Err(TeeError::AttestationFailed(format!(
                        "secondary measurement '{name}' mismatch for backend '{}'",
                        m.backend
                    )));
                }
                None => {
                    return Err(TeeError::AttestationFailed(format!(
                        "missing required secondary measurement '{name}' for backend '{}'",
                        m.backend
                    )));
                }
            }
        }
        if let Some(expected) = &self.expected_report_data
            && m.report_data != *expected
        {
            return Err(TeeError::AttestationFailed(format!(
                "report_data mismatch for backend '{}'",
                m.backend
            )));
        }
        if let Some(min_svn) = self.min_svn {
            match m.svn {
                Some(actual) if actual >= min_svn => {}
                Some(actual) => {
                    return Err(TeeError::AttestationFailed(format!(
                        "security version {actual} is below policy minimum {min_svn} for '{}'",
                        m.backend
                    )));
                }
                None => {
                    return Err(TeeError::AttestationFailed(format!(
                        "missing security version required by policy minimum {min_svn} for '{}'",
                        m.backend
                    )));
                }
            }
        }
        if let Some(max_age) = self.max_age_secs {
            let now = self
                .now_secs
                .unwrap_or_else(neo_primitives::time_provider::unix_secs);
            let ts = m.timestamp_secs.ok_or_else(|| {
                TeeError::AttestationFailed(format!(
                    "missing timestamp required for freshness check on '{}'",
                    m.backend
                ))
            })?;
            if ts > now.saturating_add(60) || now.saturating_sub(ts) > max_age {
                return Err(TeeError::AttestationFailed(format!(
                    "attestation timestamp {ts} is outside freshness window ({max_age}s around {now}) for '{}'",
                    m.backend
                )));
            }
        }
        Ok(())
    }
}

/// Optional hook for plugging in vendor-specific cryptographic root-of-trust
/// verification (Intel PCCS/DCAP, AMD VCEK/ASK/ARK, AWS Nitro Root CA, Azure MAA
/// JWKS, GCP OIDC JWKS, ARM CCA HES).
pub trait ChainVerifier: Send + Sync {
    /// Verifies raw vendor evidence bytes and returns `Ok(true)` only when the
    /// full vendor certificate/signature chain checked out cryptographically.
    fn verify_chain(&self, backend: TeeBackend, raw_evidence: &[u8]) -> TeeResult<bool>;
}

/// Unified interface implemented by every hardware, cloud, and software TEE backend.
pub trait TeeProvider: Send + Sync {
    /// Canonical backend identifier.
    fn backend(&self) -> TeeBackend;

    /// Honest assurance tier.
    fn security_tier(&self) -> SecurityTier {
        self.backend().security_tier()
    }

    /// Capability and environment detection snapshot.
    fn capabilities(&self) -> TeeCapabilities;

    /// Returns `true` when this backend can operate in the current environment.
    fn is_available(&self) -> bool;

    /// Derives or unseals a 32-byte sealing root key for `sealed_data_path`.
    fn derive_sealing_key(&self, sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>>;

    /// Parses and validates raw vendor evidence against `policy`.
    fn verify_evidence(
        &self,
        evidence: &[u8],
        policy: &TeeEvidencePolicy,
    ) -> TeeResult<TeeMeasurement>;

    /// Generates an attestation measurement binding `report_data`.
    fn attest(&self, report_data: &[u8; 64]) -> TeeResult<TeeMeasurement>;

    /// Generates an ephemeral in-memory CSPRNG session sealing key whose
    /// SHA-256 commitment is cryptographically bound into `report_data[0..32]`
    /// of a live hardware-verified attestation quote.
    ///
    /// Returns `Err(TeeError::FeatureNotEnabled)` for backends without CVM
    /// ephemeral session-key support. The returned key is volatile (never
    /// persisted to disk) and lost on process restart.
    fn init_ephemeral_session_key(&self) -> TeeResult<EphemeralSessionBinding> {
        Err(TeeError::FeatureNotEnabled(format!(
            "ephemeral attestation-bound session keys are not supported for TEE backend '{}'",
            self.backend()
        )))
    }
}

/// Domain separation prefix committed into CVM `report_data[0..32]`.
pub const CVM_SESSION_KEY_DOMAIN: &[u8] = b"neo-cvm-session-key-v1:";

/// In-memory ephemeral CVM session sealing key bound to a verified hardware quote.
pub struct EphemeralSessionBinding {
    /// Volatile 32-byte OS CSPRNG sealing root key (zeroized on drop).
    pub key: Zeroizing<[u8; 32]>,
    /// Exact 64-byte `report_data` passed to [`TeeProvider::attest`]
    /// (`SHA-256(domain || key)` in `[0..32]`, fresh CSPRNG nonce in `[32..64]`).
    pub report_data: [u8; 64],
    /// Hardware-verified attestation measurement binding `report_data`.
    pub measurement: TeeMeasurement,
}

impl fmt::Debug for EphemeralSessionBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralSessionBinding")
            .field("backend", &self.measurement.backend)
            .field(
                "crypto_chain_verified",
                &self.measurement.crypto_chain_verified,
            )
            .finish_non_exhaustive()
    }
}

/// Generates an OS CSPRNG 32-byte session key, binds
/// `SHA-256(CVM_SESSION_KEY_DOMAIN || key)` into `report_data[0..32]` alongside
/// a 32-byte CSPRNG nonce in `[32..64]`, calls [`TeeProvider::attest`], and
/// verifies that the returned measurement is hardware-backed, chain-verified,
/// and carries the exact `report_data` prefix.
pub fn bind_ephemeral_session_key(
    provider: &dyn TeeProvider,
) -> TeeResult<EphemeralSessionBinding> {
    if !provider.is_available() {
        return Err(TeeError::FeatureNotEnabled(format!(
            "TEE hardware device for '{}' is not available on this host",
            provider.backend()
        )));
    }
    let key = Zeroizing::new(neo_primitives::random::random_array::<32>());
    let nonce = neo_primitives::random::random_array::<32>();
    let mut hasher = neo_cryptography::Sha256Hasher::new();
    hasher.update(CVM_SESSION_KEY_DOMAIN);
    hasher.update(key.as_ref());
    let digest = hasher.finalize();
    let mut report_data = [0u8; 64];
    report_data[..32].copy_from_slice(&digest);
    report_data[32..].copy_from_slice(&nonce);

    let measurement = provider.attest(&report_data)?;
    if !measurement.security_tier.is_hardware() {
        return Err(TeeError::AttestationFailed(format!(
            "ephemeral CVM key binding refused non-hardware tier {:?}",
            measurement.security_tier
        )));
    }
    if !measurement.crypto_chain_verified {
        return Err(TeeError::AttestationFailed(format!(
            "ephemeral CVM key binding refused unverified attestation chain for '{}'",
            provider.backend()
        )));
    }
    if measurement.report_data.as_slice() != report_data.as_slice() {
        return Err(TeeError::AttestationFailed(format!(
            "attestation report_data did not match 64-byte session key commitment and nonce for '{}'",
            provider.backend()
        )));
    }
    Ok(EphemeralSessionBinding {
        key,
        report_data,
        measurement,
    })
}

/// Registry holding all built-in and custom [`TeeProvider`] implementations.
#[derive(Default)]
pub struct TeeProviderRegistry {
    providers: BTreeMap<TeeBackend, Arc<dyn TeeProvider>>,
}

impl fmt::Debug for TeeProviderRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let backends: Vec<&'static str> = self.providers.keys().map(|b| b.as_str()).collect();
        f.debug_struct("TeeProviderRegistry")
            .field("backends", &backends)
            .finish()
    }
}

impl TeeProviderRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            providers: BTreeMap::new(),
        }
    }

    /// Builds a registry containing all 8 built-in TEE providers (Intel SGX,
    /// Intel TDX, AMD SEV-SNP, AWS Nitro, Azure Confidential/MAA, GCP
    /// Confidential Space, ARM CCA, and the explicitly labeled Software TEE).
    #[must_use]
    pub fn with_builtins() -> Self {
        let mut reg = Self::new();
        reg.register(Arc::new(IntelSgxProvider::new()));
        reg.register(Arc::new(IntelTdxProvider::new()));
        reg.register(Arc::new(AmdSevSnpProvider::new()));
        reg.register(Arc::new(AwsNitroProvider::new()));
        reg.register(Arc::new(AzureConfidentialProvider::new()));
        reg.register(Arc::new(GcpConfidentialProvider::new()));
        reg.register(Arc::new(ArmCcaProvider::new()));
        reg.register(Arc::new(SoftwareTeeProvider::new()));
        reg
    }

    /// Registers or replaces the provider for `provider.backend()`.
    pub fn register(&mut self, provider: Arc<dyn TeeProvider>) {
        self.providers.insert(provider.backend(), provider);
    }

    /// Looks up a registered provider by backend identifier.
    #[must_use]
    pub fn get(&self, backend: TeeBackend) -> Option<Arc<dyn TeeProvider>> {
        self.providers.get(&backend).cloned()
    }

    /// Resolves a backend by string name (supports aliases like `"nitro"`, `"snp"`, `"sw"`).
    pub fn resolve_name(&self, name: &str) -> TeeResult<Arc<dyn TeeProvider>> {
        let backend = TeeBackend::from_str(name).map_err(TeeError::AttestationFailed)?;
        self.get(backend).ok_or_else(|| {
            TeeError::FeatureNotEnabled(format!("TEE backend '{backend}' is not registered"))
        })
    }

    /// Returns capability snapshots for all registered providers in preference order.
    #[must_use]
    pub fn probe_all(&self) -> Vec<TeeCapabilities> {
        let mut out = Vec::with_capacity(self.providers.len());
        for backend in TeeBackend::ALL {
            if let Some(p) = self.providers.get(&backend) {
                out.push(p.capabilities());
            }
        }
        out
    }

    /// Selects the highest-assurance available provider.
    ///
    /// Never selects [`TeeBackend::Software`] unless `allow_software` is `true`
    /// (zero silent downgrade from hardware TEE expectation to software).
    pub fn select_auto(&self, allow_software: bool) -> TeeResult<Arc<dyn TeeProvider>> {
        for backend in TeeBackend::ALL {
            if !backend.is_hardware() && !allow_software {
                continue;
            }
            if let Some(p) = self.providers.get(&backend)
                && p.is_available()
            {
                return Ok(p.clone());
            }
        }
        Err(TeeError::FeatureNotEnabled(if allow_software {
            "no TEE backend (hardware or software) is registered".to_string()
        } else {
            "no hardware TEE backend detected on this host (pass allow_software=true or \
             explicitly select `software` if software-only isolation is intended)"
                .to_string()
        }))
    }
}

/// Checks whether any of the given device/sysfs paths exists locally.
pub(crate) fn any_path_exists(paths: &[&str]) -> bool {
    paths.iter().any(|p| Path::new(p).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_parsing_and_auto_selection_never_silently_downgrades() {
        assert_eq!("sgx".parse::<TeeBackend>().unwrap(), TeeBackend::IntelSgx);
        assert_eq!("tdx".parse::<TeeBackend>().unwrap(), TeeBackend::IntelTdx);
        assert_eq!(
            "sev-snp".parse::<TeeBackend>().unwrap(),
            TeeBackend::AmdSevSnp
        );
        assert_eq!("nitro".parse::<TeeBackend>().unwrap(), TeeBackend::AwsNitro);
        assert_eq!(
            "azure_maa".parse::<TeeBackend>().unwrap(),
            TeeBackend::AzureConfidential
        );
        assert_eq!(
            "gcp_space".parse::<TeeBackend>().unwrap(),
            TeeBackend::GcpConfidential
        );
        assert_eq!("cca".parse::<TeeBackend>().unwrap(), TeeBackend::ArmCca);
        assert_eq!("sw".parse::<TeeBackend>().unwrap(), TeeBackend::Software);

        let reg = TeeProviderRegistry::with_builtins();
        assert_eq!(reg.probe_all().len(), 8);

        // When no hardware device exists, `allow_software = false` MUST fail closed.
        let any_hw = reg
            .probe_all()
            .iter()
            .any(|c| c.backend.is_hardware() && c.device_detected);
        if !any_hw {
            assert!(reg.select_auto(false).is_err());
        }
        let chosen = reg
            .select_auto(true)
            .expect("software allowed selects a provider");
        if !any_hw {
            assert_eq!(chosen.backend(), TeeBackend::Software);
            assert_eq!(chosen.security_tier(), SecurityTier::Software);
        }
    }

    #[test]
    fn bind_ephemeral_session_key_rejects_nonce_tampering() {
        #[derive(Debug)]
        struct ReplayedNonceProvider {
            zero_nonce: bool,
        }

        impl TeeProvider for ReplayedNonceProvider {
            fn backend(&self) -> TeeBackend {
                TeeBackend::IntelTdx
            }

            fn security_tier(&self) -> SecurityTier {
                SecurityTier::HardwareConfidentialVm
            }

            fn capabilities(&self) -> TeeCapabilities {
                TeeCapabilities {
                    backend: TeeBackend::IntelTdx,
                    security_tier: SecurityTier::HardwareConfidentialVm,
                    supported_clouds: Vec::new(),
                    hardware_attested_capable: true,
                    device_detected: true,
                    supports_fresh_quote: true,
                    probed_paths: Vec::new(),
                    notes: String::new(),
                }
            }

            fn is_available(&self) -> bool {
                true
            }

            fn attest(&self, report_data: &[u8; 64]) -> TeeResult<TeeMeasurement> {
                let mut echoed = report_data.to_vec();
                if self.zero_nonce {
                    echoed[32..].fill(0);
                }
                Ok(TeeMeasurement {
                    backend: TeeBackend::IntelTdx,
                    security_tier: SecurityTier::HardwareConfidentialVm,
                    primary_measurement: vec![0x11; 32],
                    secondary_measurements: BTreeMap::new(),
                    report_data: echoed,
                    debug: false,
                    svn: None,
                    crypto_chain_verified: true,
                    timestamp_secs: None,
                    raw_evidence: None,
                    aux_blob: None,
                    platform_claims: BTreeMap::new(),
                })
            }

            fn verify_evidence(
                &self,
                _evidence: &[u8],
                _policy: &TeeEvidencePolicy,
            ) -> TeeResult<TeeMeasurement> {
                Err(TeeError::FeatureNotEnabled("unused".to_string()))
            }

            fn derive_sealing_key(
                &self,
                _sealed_data_path: &Path,
            ) -> TeeResult<Zeroizing<[u8; 32]>> {
                Err(TeeError::FeatureNotEnabled("unused".to_string()))
            }
        }

        let tampered = bind_ephemeral_session_key(&ReplayedNonceProvider { zero_nonce: true });
        assert!(
            matches!(tampered, Err(TeeError::AttestationFailed(_))),
            "replayed/zeroed nonce in report_data[32..64] must be rejected"
        );
        let ok = bind_ephemeral_session_key(&ReplayedNonceProvider { zero_nonce: false });
        assert!(ok.is_ok(), "exact 64-byte report_data match must succeed");
    }

    #[test]
    fn max_age_enforced_even_without_explicit_now_secs() {
        let policy = TeeEvidencePolicy {
            require_hardware: false,
            require_crypto_chain_verified: false,
            max_age_secs: Some(300),
            now_secs: None,
            ..TeeEvidencePolicy::default()
        };
        let stale = TeeMeasurement {
            backend: TeeBackend::AwsNitro,
            security_tier: SecurityTier::HardwareEnclave,
            primary_measurement: vec![0xAA; 48],
            secondary_measurements: BTreeMap::new(),
            report_data: Vec::new(),
            debug: false,
            svn: None,
            crypto_chain_verified: true,
            timestamp_secs: Some(1),
            raw_evidence: None,
            aux_blob: None,
            platform_claims: BTreeMap::new(),
        };
        assert!(policy.check(&stale).is_err());

        let missing = TeeMeasurement {
            timestamp_secs: None,
            ..stale
        };
        assert!(policy.check(&missing).is_err());
    }
}
