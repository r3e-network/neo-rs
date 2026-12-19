//! Cross-platform hardware-backed non-exportable P-256 signing key roots
//! (`Tier 2` key isolation, orthogonal to `Tier 1` confidential-compute TEEs).
//!
//! Neo N3 natively uses NIST P-256 (`secp256r1`), which is supported directly in
//! hardware by:
//!
//! - **Windows**: TPM 2.0 / Microsoft Pluton via CNG (`MS_PLATFORM_CRYPTO_PROVIDER`)
//! - **macOS**: Apple Silicon Secure Enclave (`kSecAttrTokenIDSecureEnclave`)
//! - **Linux / cross-OS**: PKCS#11 HSM tokens & `AF_VSOCK` AWS Nitro Enclave agents
//!
//! Separating [`HardwareKeyProvider`] from [`crate::tee::providers::TeeProvider`]
//! guarantees TPM/Secure Enclave key isolation is never misrepresented as
//! confidential-memory remote attestation.
//!
//! Written in 100% safe Rust (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

use crate::signing::error::{SignError, SignErrorCode, SignResult};
use crate::signing::types::SecurityLevel;

/// Cross-OS hardware key backend families supporting native NIST P-256.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardwareKeyKind {
    /// Windows CNG Platform Crypto Provider (TPM 2.0 / Microsoft Pluton).
    Tpm2Cng,
    /// Apple Silicon Secure Enclave (`Security.framework`).
    AppleSecureEnclave,
    /// PKCS#11 Hardware Security Module token.
    Pkcs11,
    /// Isolated AWS Nitro Enclave signing agent over `AF_VSOCK`.
    NitroVsock,
}

impl HardwareKeyKind {
    /// Canonical snake_case identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tpm2Cng => "tpm2_cng",
            Self::AppleSecureEnclave => "apple_secure_enclave",
            Self::Pkcs11 => "pkcs11",
            Self::NitroVsock => "nitro_vsock",
        }
    }

    /// Honest key-isolation security level (never claims confidential VM attestation).
    #[must_use]
    pub const fn security_level(self) -> SecurityLevel {
        match self {
            Self::Tpm2Cng | Self::AppleSecureEnclave | Self::Pkcs11 => SecurityLevel::Hsm,
            Self::NitroVsock => SecurityLevel::RemoteHardwareTee,
        }
    }
}

/// Capability probe snapshot for one [`HardwareKeyKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareKeyCapabilities {
    /// Backend family.
    pub kind: HardwareKeyKind,
    /// Whether this OS target matches the native backend.
    pub os_supported: bool,
    /// Whether the native platform binding is wired and available in this build.
    pub available_in_build: bool,
    /// Honest operational note explaining current build status and requirements.
    pub notes: String,
}

/// Orthogonal interface for non-exportable hardware P-256 signing keys.
pub trait HardwareKeyProvider: Send + Sync {
    /// Backend family identifier.
    fn kind(&self) -> HardwareKeyKind;

    /// Honest availability snapshot for the current host and build.
    fn capabilities(&self) -> HardwareKeyCapabilities;

    /// Returns the compressed 33-byte NIST P-256 public key for `key_label`.
    fn public_key_compressed(&self, key_label: &str) -> SignResult<[u8; 33]>;

    /// Signs a pre-hashed 32-byte SHA-256 digest with the non-exportable P-256
    /// key identified by `key_label`, returning the 64-byte raw `r || s` signature.
    fn sign_prehash(&self, key_label: &str, digest32: &[u8; 32]) -> SignResult<[u8; 64]>;
}

/// Probes native hardware P-256 key roots on the current host OS honestly
/// (reports `available_in_build = false` until the platform-native binding is
/// enabled and verified; never falls back to a fake software key).
#[must_use]
pub fn probe_hardware_key_roots() -> Vec<HardwareKeyCapabilities> {
    vec![
        HardwareKeyCapabilities {
            kind: HardwareKeyKind::Tpm2Cng,
            os_supported: cfg!(windows),
            available_in_build: cfg!(all(windows, feature = "windows-tpm")),
            notes: "Windows CNG MS_PLATFORM_CRYPTO_PROVIDER (TPM 2.0 / Pluton); enable `windows-tpm` feature (refuses software fallback)"
                .to_string(),
        },
        HardwareKeyCapabilities {
            kind: HardwareKeyKind::AppleSecureEnclave,
            os_supported: cfg!(target_os = "macos"),
            available_in_build: false,
            notes:
                "macOS Apple Silicon Secure Enclave (kSecAttrTokenIDSecureEnclave) target slot; \
                    requires Security.framework binding (refuses software fallback)"
                    .to_string(),
        },
        HardwareKeyCapabilities {
            kind: HardwareKeyKind::Pkcs11,
            os_supported: true,
            available_in_build: cfg!(feature = "hsm-pkcs11"),
            notes: "PKCS#11 HSM signing backend (enabled via `hsm-pkcs11` feature)".to_string(),
        },
        HardwareKeyCapabilities {
            kind: HardwareKeyKind::NitroVsock,
            os_supported: cfg!(target_os = "linux"),
            available_in_build: false,
            notes: "AWS Nitro Enclaves AF_VSOCK agent transport target slot; pair with \
                    AwsNitroChainVerifier (pinned Root-G1 DER)"
                .to_string(),
        },
    ]
}

/// Fail-closed error helper for OS-native hardware key bindings not yet linked.
pub fn unavailable_hardware_key_error(kind: HardwareKeyKind) -> SignError {
    SignError::new(
        SignErrorCode::CapabilityUnavailable,
        format!(
            "hardware key backend '{}' is not linked in this build (refusing software fallback)",
            kind.as_str()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_key_probes_report_honest_tiers_without_faking_availability() {
        let probes = probe_hardware_key_roots();
        assert_eq!(probes.len(), 4);
        assert_eq!(
            HardwareKeyKind::Tpm2Cng.security_level(),
            SecurityLevel::Hsm
        );
        assert_eq!(
            HardwareKeyKind::AppleSecureEnclave.security_level(),
            SecurityLevel::Hsm
        );
        assert_eq!(
            HardwareKeyKind::NitroVsock.security_level(),
            SecurityLevel::RemoteHardwareTee
        );
        let tpm = probes
            .iter()
            .find(|p| p.kind == HardwareKeyKind::Tpm2Cng)
            .unwrap();
        assert_eq!(tpm.os_supported, cfg!(windows));
        assert_eq!(
            tpm.available_in_build,
            cfg!(all(windows, feature = "windows-tpm"))
        );
        assert!(
            unavailable_hardware_key_error(HardwareKeyKind::Tpm2Cng)
                .to_string()
                .contains("tpm2_cng")
        );
    }
}
