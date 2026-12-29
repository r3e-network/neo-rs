use super::*;
use neo_primitives::time_provider::unix_secs;
impl AttestationService {
    /// Generate an attestation report with custom report data
    pub fn generate_report(&self, user_data: &[u8]) -> TeeResult<AttestationReport> {
        #[cfg(feature = "tee-sgx")]
        let report_data = crate::tee::sgx::report_data_from_user_data(user_data);

        #[cfg(not(feature = "tee-sgx"))]
        let report_data = {
            let mut data = [0u8; 64];
            let len = user_data.len().min(64);
            data[..len].copy_from_slice(&user_data[..len]);
            data
        };

        let backend = self._enclave.config().backend;
        if backend != crate::tee::providers::TeeBackend::IntelSgx {
            return self.generate_provider_report(backend, report_data);
        }

        #[cfg(feature = "tee-sgx")]
        {
            self.generate_sgx_report(report_data)
        }

        #[cfg(not(feature = "tee-sgx"))]
        {
            self.generate_simulated_report(report_data)
        }
    }

    fn generate_provider_report(
        &self,
        backend: crate::tee::providers::TeeBackend,
        report_data: [u8; 64],
    ) -> TeeResult<AttestationReport> {
        use crate::tee::providers::{TeeBackend, TeeProvider, TeeProviderRegistry};

        if let Some(binding) = self._enclave.cvm_attestation_measurement()
            && binding.report_data.as_slice() == report_data.as_slice()
        {
            return Ok(Self::report_from_measurement(&binding, report_data));
        }

        if let Some(custom) = self._enclave.custom_provider() {
            let measurement = custom.attest(&report_data)?;
            return Ok(Self::report_from_measurement(&measurement, report_data));
        }

        if backend == TeeBackend::Software {
            let provider = crate::tee::providers::SoftwareTeeProvider::new();
            provider.derive_sealing_key(&self._enclave.config().sealed_data_path)?;
            let measurement = provider.attest(&report_data)?;
            return Ok(Self::report_from_measurement(&measurement, report_data));
        }

        let provider: std::sync::Arc<dyn TeeProvider> = TeeProviderRegistry::with_builtins()
            .get(backend)
            .ok_or_else(|| {
                TeeError::FeatureNotEnabled(format!("TEE backend '{backend}' is not registered"))
            })?;
        let measurement = provider.attest(&report_data)?;
        Ok(Self::report_from_measurement(&measurement, report_data))
    }

    fn report_from_measurement(
        measurement: &crate::tee::providers::TeeMeasurement,
        report_data: [u8; 64],
    ) -> AttestationReport {
        let mut mrenclave = [0u8; 32];
        let copy_len = measurement.primary_measurement.len().min(32);
        mrenclave[..copy_len].copy_from_slice(&measurement.primary_measurement[..copy_len]);
        let raw = measurement.raw_evidence.clone().unwrap_or_default();
        let is_hardware = measurement.security_tier.is_hardware()
            && measurement.crypto_chain_verified
            && !measurement.debug;
        AttestationReport {
            version: 1,
            report_type: if is_hardware {
                ReportType::Remote
            } else {
                ReportType::Simulated
            },
            mrenclave,
            mrsigner: [0u8; 32],
            isv_prod_id: 0,
            isv_svn: measurement
                .svn
                .map_or(0, |s| u16::try_from(s).unwrap_or(u16::MAX)),
            report_data,
            timestamp: std::time::SystemTime::now(),
            cpu_svn: [0u8; 16],
            attributes: crate::tee::attestation::report::EnclaveAttributes {
                debug: measurement.debug,
                mode64bit: true,
                provision_key: false,
                einit_token: false,
                key_separation: measurement.security_tier.is_hardware(),
            },
            quote: if raw.is_empty() {
                None
            } else {
                Some(raw.clone())
            },
            raw_report: raw,
        }
    }

    /// Generate a report binding to a specific public key (for key attestation)
    pub fn attest_key(&self, public_key: &[u8]) -> TeeResult<AttestationReport> {
        // Hash the public key to fit in report data
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"neo-tee-key-attestation");
        hasher.update(public_key);
        let hash = hasher.finalize();

        let mut report_data = [0u8; 64];
        report_data[..32].copy_from_slice(&hash);

        // Include timestamp in second half
        let timestamp = unix_secs();
        report_data[32..40].copy_from_slice(&timestamp.to_le_bytes());

        self.generate_report(&report_data)
    }

    /// Generate a report for mempool ordering proof
    pub fn attest_ordering(
        &self,
        merkle_root: &[u8; 32],
        batch_id: u64,
    ) -> TeeResult<AttestationReport> {
        let mut report_data = [0u8; 64];
        report_data[..32].copy_from_slice(merkle_root);
        report_data[32..40].copy_from_slice(&batch_id.to_le_bytes());

        let timestamp = unix_secs();
        report_data[40..48].copy_from_slice(&timestamp.to_le_bytes());

        self.generate_report(&report_data)
    }

    /// Verify an attestation report with full validation
    #[cfg(feature = "tee-sgx")]
    fn generate_sgx_report(&self, report_data: [u8; 64]) -> TeeResult<AttestationReport> {
        if self._enclave.config().simulation {
            if !self.config.allow_simulated {
                return Err(TeeError::FeatureNotEnabled(
                    "simulated attestation is disabled and enclave is in simulation mode"
                        .to_string(),
                ));
            }

            debug!(
                "SGX hardware feature enabled but enclave is in simulation mode; emitting simulated attestation report"
            );
            return Ok(AttestationReport::simulated(report_data));
        }

        // R16: the returned evidence is always hardware-verified for exactly
        // this request's report data — either the init-time quote already
        // binds it, or a fresh DCAP-verified quote was produced for it via the
        // operator quote service. Initialization evidence is never
        // re-presented as a proof for a different request.
        let evidence = self._enclave.attest_fresh_evidence(&report_data)?;
        Ok(Self::report_from_verified_evidence(evidence))
    }

    /// Build a strict-mode report from hardware-verified quote evidence.
    #[cfg(feature = "tee-sgx")]
    fn report_from_verified_evidence(
        evidence: crate::tee::sgx::VerifiedSgxEvidence,
    ) -> AttestationReport {
        AttestationReport {
            version: 1,
            report_type: ReportType::Remote,
            mrenclave: evidence.mrenclave,
            mrsigner: evidence.mrsigner,
            isv_prod_id: evidence.isv_prod_id,
            isv_svn: evidence.isv_svn,
            report_data: evidence.report_data,
            timestamp: std::time::SystemTime::now(),
            cpu_svn: evidence.cpu_svn,
            attributes: crate::tee::attestation::report::EnclaveAttributes {
                debug: (evidence.attributes[0] & 0x02) != 0,
                mode64bit: (evidence.attributes[0] & 0x04) != 0,
                provision_key: (evidence.attributes[0] & 0x10) != 0,
                einit_token: (evidence.attributes[0] & 0x20) != 0,
                key_separation: true,
            },
            raw_report: evidence.quote.clone(),
            quote: Some(evidence.quote),
        }
    }

    #[cfg(not(feature = "tee-sgx"))]
    fn generate_simulated_report(&self, report_data: [u8; 64]) -> TeeResult<AttestationReport> {
        trace_info!("Generating simulated attestation report");
        Ok(AttestationReport::simulated(report_data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tee::providers::{SecurityTier, TeeBackend, TeeMeasurement};
    use std::collections::BTreeMap;

    #[test]
    fn report_svn_saturates_to_u16_max() {
        let measurement = TeeMeasurement {
            backend: TeeBackend::Software,
            security_tier: SecurityTier::Software,
            report_data: vec![0u8; 64],
            primary_measurement: vec![1u8; 32],
            secondary_measurements: BTreeMap::new(),
            debug: false,
            svn: Some(65_536),
            crypto_chain_verified: false,
            timestamp_secs: None,
            raw_evidence: None,
            aux_blob: None,
            platform_claims: BTreeMap::new(),
        };
        let report = AttestationService::report_from_measurement(&measurement, [0u8; 64]);
        assert_eq!(report.isv_svn, u16::MAX);
    }

    #[test]
    fn software_report_uses_sealed_root_key_and_custom_provider() {
        use crate::tee::enclave::{EnclaveConfig, TeeEnclave};
        use crate::tee::providers::{SoftwareTeeProvider, TeeEvidencePolicy, TeeProvider};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let cfg = EnclaveConfig {
            backend: TeeBackend::Software,
            sealed_data_path: dir.path().to_path_buf(),
            ..EnclaveConfig::default()
        };
        let enclave = Arc::new(TeeEnclave::new(cfg.clone()));
        enclave.initialize().unwrap();
        let svc = AttestationService::new(enclave).unwrap();
        let report = svc.generate_report(b"nonce").unwrap();

        let verifier = SoftwareTeeProvider::new();
        verifier.derive_sealing_key(dir.path()).unwrap();
        let policy = TeeEvidencePolicy {
            allowed_backends: vec![TeeBackend::Software],
            require_hardware: false,
            require_crypto_chain_verified: false,
            allow_debug: true,
            ..TeeEvidencePolicy::default()
        };
        assert!(
            verifier
                .verify_evidence(&report.raw_report, &policy)
                .is_ok()
        );

        struct CountingProvider {
            inner: SoftwareTeeProvider,
            seal_calls: AtomicUsize,
            attest_calls: AtomicUsize,
        }
        impl TeeProvider for CountingProvider {
            fn backend(&self) -> TeeBackend {
                TeeBackend::Software
            }
            fn security_tier(&self) -> SecurityTier {
                SecurityTier::Software
            }
            fn capabilities(&self) -> crate::tee::providers::TeeCapabilities {
                self.inner.capabilities()
            }
            fn is_available(&self) -> bool {
                true
            }
            fn derive_sealing_key(
                &self,
                path: &std::path::Path,
            ) -> TeeResult<zeroize::Zeroizing<[u8; 32]>> {
                self.seal_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.derive_sealing_key(path)
            }
            fn attest(&self, data: &[u8; 64]) -> TeeResult<TeeMeasurement> {
                self.attest_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.attest(data)
            }
            fn verify_evidence(
                &self,
                ev: &[u8],
                pol: &TeeEvidencePolicy,
            ) -> TeeResult<TeeMeasurement> {
                self.inner.verify_evidence(ev, pol)
            }
        }

        let dir2 = tempfile::tempdir().unwrap();
        let custom = Arc::new(CountingProvider {
            inner: SoftwareTeeProvider::new(),
            seal_calls: AtomicUsize::new(0),
            attest_calls: AtomicUsize::new(0),
        });
        let cfg2 = EnclaveConfig {
            backend: TeeBackend::Software,
            sealed_data_path: dir2.path().to_path_buf(),
            ..EnclaveConfig::default()
        };
        let enclave2 = Arc::new(TeeEnclave::new_with_provider(cfg2, custom.clone()));
        enclave2.initialize().unwrap();
        let svc2 = AttestationService::new(enclave2).unwrap();
        let _ = svc2.generate_report(b"custom").unwrap();
        assert!(custom.seal_calls.load(Ordering::Relaxed) >= 1);
        assert_eq!(custom.attest_calls.load(Ordering::Relaxed), 1);
    }
}
