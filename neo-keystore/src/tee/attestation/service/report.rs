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

        if backend == TeeBackend::Software {
            let provider = crate::tee::providers::SoftwareTeeProvider::new();
            let measurement = provider.attest(&report_data)?;
            return Ok(Self::report_from_measurement(&measurement, report_data));
        }

        let provider: std::sync::Arc<dyn TeeProvider> =
            if let Some(custom) = self._enclave.custom_provider() {
                custom
            } else {
                TeeProviderRegistry::with_builtins()
                    .get(backend)
                    .ok_or_else(|| {
                        TeeError::FeatureNotEnabled(format!(
                            "TEE backend '{backend}' is not registered"
                        ))
                    })?
            };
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
            isv_svn: measurement.svn.unwrap_or(0) as u16,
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
            return Ok(AttestationReport::simulated_with_measurements(
                report_data,
                self.expected_mrenclave(),
                [0u8; 32],
            ));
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
