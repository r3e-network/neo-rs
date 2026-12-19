//! Intel SGX provider adapter wrapping `crate::tee::sgx`.
//!
//! When built with `--features tee-sgx`, delegates quote verification to
//! Intel DCAP (`libsgx_dcap_quoteverify`) and marks `crypto_chain_verified = true`
//! upon cryptographic DCAP verification. Without `tee-sgx`, fails closed with
//! [`TeeError::FeatureNotEnabled`].

#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;

use zeroize::Zeroizing;

use super::{
    ChainVerifier, SecurityTier, TeeBackend, TeeCapabilities, TeeEvidencePolicy, TeeMeasurement,
    TeeProvider, any_path_exists,
};
use crate::tee::error::{TeeError, TeeResult};

const SGX_DEVICE_PATHS: &[&str] = &["/dev/sgx_enclave", "/dev/sgx/enclave", "/dev/isgx"];

/// Intel SGX hardware provider adapter.
///
/// Supports either the pure-Rust offline [`super::IntelSgxDcapVerifier`]
/// (attached via [`Self::with_chain_verifier`], works on Linux/Windows/macOS/WASM
/// without `libloading` or `libsgx_dcap_quoteverify.so`) or the legacy Linux
/// `tee-sgx` DCAP adapter.
#[derive(Default)]
pub struct IntelSgxProvider {
    chain_verifier: Option<Arc<dyn ChainVerifier>>,
}

impl std::fmt::Debug for IntelSgxProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntelSgxProvider")
            .field("has_chain_verifier", &self.chain_verifier.is_some())
            .finish()
    }
}

impl IntelSgxProvider {
    /// Creates an Intel SGX provider adapter.
    #[must_use]
    pub fn new() -> Self {
        Self {
            chain_verifier: None,
        }
    }

    /// Attaches a pure-Rust Intel DCAP Quote v3 verifier (no C++ `.so` needed).
    #[must_use]
    pub fn with_chain_verifier(mut self, verifier: Arc<dyn ChainVerifier>) -> Self {
        self.chain_verifier = Some(verifier);
        self
    }
}

impl TeeProvider for IntelSgxProvider {
    fn backend(&self) -> TeeBackend {
        TeeBackend::IntelSgx
    }

    fn capabilities(&self) -> TeeCapabilities {
        let compiled = cfg!(feature = "tee-sgx");
        TeeCapabilities {
            backend: TeeBackend::IntelSgx,
            security_tier: SecurityTier::HardwareEnclave,
            supported_clouds: TeeBackend::IntelSgx.supported_clouds().to_vec(),
            hardware_attested_capable: compiled,
            device_detected: any_path_exists(SGX_DEVICE_PATHS),
            supports_fresh_quote: false,
            probed_paths: SGX_DEVICE_PATHS.iter().map(|s| (*s).to_string()).collect(),
            notes: if compiled {
                "Intel DCAP quote verification compiled in (--features tee-sgx). Per-request \
                 fresh quotes require the operator DCAP sidecar (NEO_TEE_SGX_QUOTE_SERVICE=1)."
                    .to_string()
            } else {
                "Rebuild with --features tee-sgx to enable Intel DCAP quote verification and \
                 runtime sealing-key binding."
                    .to_string()
            },
        }
    }

    fn is_available(&self) -> bool {
        cfg!(feature = "tee-sgx") && any_path_exists(SGX_DEVICE_PATHS)
    }

    fn derive_sealing_key(&self, sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>> {
        #[cfg(feature = "tee-sgx")]
        {
            let material =
                crate::tee::sgx::verify_runtime_evidence(sealed_data_path, None, None, 1, false)?;
            Ok(Zeroizing::new(material.sealing_key))
        }
        #[cfg(not(feature = "tee-sgx"))]
        {
            let _ = sealed_data_path;
            Err(TeeError::FeatureNotEnabled(
                "Intel SGX sealing requires rebuilding with `--features tee-sgx`".to_string(),
            ))
        }
    }

    fn verify_evidence(
        &self,
        evidence: &[u8],
        policy: &TeeEvidencePolicy,
    ) -> TeeResult<TeeMeasurement> {
        // Pure-Rust DCAP Quote v3 path (zero `libloading` / C++ `.so` dependency).
        if let Some(verifier) = &self.chain_verifier {
            const SGX_HEADER_LEN: usize = 48;
            const SGX_REPORT_LEN: usize = 384;
            if evidence.len() < SGX_HEADER_LEN + SGX_REPORT_LEN + 4 {
                return Err(TeeError::AttestationFailed(
                    "SGX Quote v3 too short".to_string(),
                ));
            }
            let version = u16::from_le_bytes([evidence[0], evidence[1]]);
            let tee_type = u32::from_le_bytes(evidence[4..8].try_into().unwrap());
            if version != 3 || tee_type != 0 {
                return Err(TeeError::AttestationFailed(format!(
                    "expected SGX Quote v3 (version=3, tee_type=0), got version={version}, tee_type={tee_type:#x}"
                )));
            }
            let verified_chain = verifier.verify_chain(TeeBackend::IntelSgx, evidence)?;
            let body = &evidence[SGX_HEADER_LEN..SGX_HEADER_LEN + SGX_REPORT_LEN];
            // ISVReport offsets (384 bytes): cpu_svn(0..16), attributes(48..64),
            // mr_enclave(64..96), mr_signer(128..160), isv_prod_id(256..258),
            // isv_svn(258..260), report_data(320..384).
            let mut secondary = std::collections::BTreeMap::new();
            secondary.insert("mrsigner".to_string(), body[128..160].to_vec());
            secondary.insert("cpu_svn".to_string(), body[0..16].to_vec());
            let mut claims = std::collections::BTreeMap::new();
            claims.insert(
                "isv_prod_id".to_string(),
                u16::from_le_bytes([body[256], body[257]]).to_string(),
            );
            let measurement = TeeMeasurement {
                backend: TeeBackend::IntelSgx,
                security_tier: SecurityTier::HardwareEnclave,
                report_data: body[320..384].to_vec(),
                primary_measurement: body[64..96].to_vec(),
                secondary_measurements: secondary,
                debug: (body[48] & 0x02) != 0,
                svn: Some(u64::from(u16::from_le_bytes([body[258], body[259]]))),
                crypto_chain_verified: verified_chain,
                timestamp_secs: None,
                raw_evidence: Some(evidence.to_vec()),
                aux_blob: None,
                platform_claims: claims,
            };
            policy.check(&measurement)?;
            return Ok(measurement);
        }

        #[cfg(feature = "tee-sgx")]
        {
            let expected_mr: Option<[u8; 32]> = match &policy.expected_primary_measurement {
                Some(v) => Some(v.as_slice().try_into().map_err(|_| {
                    TeeError::AttestationFailed(
                        "expected SGX MRENCLAVE must be exactly 32 bytes".to_string(),
                    )
                })?),
                None => None,
            };
            let expected_mrsigner: Option<[u8; 32]> =
                match policy.expected_secondary_measurements.get("mrsigner") {
                    Some(v) => Some(v.as_slice().try_into().map_err(|_| {
                        TeeError::AttestationFailed(
                            "expected SGX MRSIGNER must be exactly 32 bytes".to_string(),
                        )
                    })?),
                    None => None,
                };
            let min_isv_svn = policy
                .min_svn
                .map(|s| u16::try_from(s).unwrap_or(u16::MAX))
                .unwrap_or(1);

            let verified = crate::tee::sgx::verify_quote_evidence(
                evidence,
                expected_mr,
                expected_mrsigner,
                min_isv_svn,
                policy.allow_debug,
            )?;
            let mut secondary = std::collections::BTreeMap::new();
            secondary.insert("mrsigner".to_string(), verified.mrsigner.to_vec());
            secondary.insert("cpu_svn".to_string(), verified.cpu_svn.to_vec());
            let mut claims = std::collections::BTreeMap::new();
            claims.insert("isv_prod_id".to_string(), verified.isv_prod_id.to_string());
            let measurement = TeeMeasurement {
                backend: TeeBackend::IntelSgx,
                security_tier: SecurityTier::HardwareEnclave,
                report_data: verified.report_data.to_vec(),
                primary_measurement: verified.mrenclave.to_vec(),
                secondary_measurements: secondary,
                debug: (verified.attributes[0] & 0x02) != 0,
                svn: Some(u64::from(verified.isv_svn)),
                crypto_chain_verified: true,
                timestamp_secs: None,
                raw_evidence: Some(evidence.to_vec()),
                aux_blob: None,
                platform_claims: claims,
            };
            policy.check(&measurement)?;
            Ok(measurement)
        }
        #[cfg(not(feature = "tee-sgx"))]
        {
            let _ = (evidence, policy);
            Err(TeeError::FeatureNotEnabled(
                "Intel SGX quote verification requires rebuilding with `--features tee-sgx`"
                    .to_string(),
            ))
        }
    }

    fn attest(&self, _report_data: &[u8; 64]) -> TeeResult<TeeMeasurement> {
        Err(TeeError::FeatureNotEnabled(
            "Intel SGX per-request quotes require NEO_TEE_SGX_QUOTE_SERVICE=1 and a DCAP sidecar \
             (see docs/tee-sgx-quote-service.md)"
                .to_string(),
        ))
    }
}
