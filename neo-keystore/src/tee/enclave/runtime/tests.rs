use super::*;
use tempfile::tempdir;

#[test]
fn test_enclave_lifecycle() {
    let temp = tempdir().unwrap();
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true,
        ..Default::default()
    };

    let enclave = TeeEnclave::new(config);
    assert_eq!(enclave.state(), EnclaveState::Uninitialized);

    let result = enclave.initialize().unwrap();
    assert_eq!(result.state, EnclaveState::Ready);
    assert!(result.sealing_key_derived);
    assert_eq!(enclave.state(), EnclaveState::Ready);
    assert!(enclave.is_ready());

    // Test monotonic counter
    let c1 = enclave.increment_counter().unwrap();
    let c2 = enclave.increment_counter().unwrap();
    assert_eq!(c2, c1 + 1);
    assert!(enclave.sealing_key().is_ok());

    enclave.shutdown().unwrap();
    assert_eq!(enclave.state(), EnclaveState::Uninitialized);
    assert!(enclave.sealing_key().is_err());
}

#[test]
fn test_corrupt_monotonic_counter_fails_closed() {
    let temp = tempdir().unwrap();
    let counter_path = temp.path().join(".monotonic_counter");
    std::fs::write(&counter_path, [0u8; 4]).expect("write truncated counter");

    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true,
        ..Default::default()
    };

    let enclave = TeeEnclave::new(config);
    let err = enclave
        .initialize()
        .expect_err("corrupt counter must fail closed");
    match err {
        TeeError::EnclaveInitError { error, .. } => {
            assert_eq!(error, EnclaveInitError::CounterLoadFailed);
        }
        other => panic!("unexpected error: {other}"),
    }
    assert!(!enclave.is_ready());
}

#[test]
fn test_sealing_key_is_refused_after_failed_initialization() {
    let temp = tempdir().unwrap();
    let counter_path = temp.path().join(".monotonic_counter");
    std::fs::write(&counter_path, [0u8; 4]).expect("write truncated counter");

    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true,
        ..Default::default()
    };
    let enclave = TeeEnclave::new(config);
    assert!(enclave.initialize().is_err());
    assert!(enclave.sealing_key().is_err());
}

#[test]
fn test_counter_increment_is_durably_replaced() {
    let temp = tempdir().unwrap();
    let counter_path = temp.path().join(".monotonic_counter");
    std::fs::write(&counter_path, 7_u64.to_le_bytes()).expect("write prior counter");
    // A counter history needs its rollback floor witness.
    crate::tee::enclave::rollback_floor::store(
        &crate::tee::enclave::rollback_floor::floor_path(temp.path()),
        7,
    )
    .expect("prior floor");

    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true,
        ..Default::default()
    };
    let enclave = TeeEnclave::new(config);
    enclave.initialize().unwrap();
    assert_eq!(enclave.increment_counter().unwrap(), 8);

    assert_eq!(std::fs::read(&counter_path).unwrap(), 8_u64.to_le_bytes());
    assert!(!temp.path().join(".monotonic_counter.tmp").exists());
}

#[test]
fn test_double_initialization() {
    let temp = tempdir().unwrap();
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true,
        ..Default::default()
    };

    let enclave = TeeEnclave::new(config);
    enclave.initialize().unwrap();

    // Second initialization should fail
    let result = enclave.initialize();
    assert!(result.is_err());

    match result.unwrap_err() {
        TeeError::EnclaveInitError { error, .. } => {
            assert_eq!(error, EnclaveInitError::AlreadyInitialized);
        }
        _ => panic!("Expected AlreadyInitialized error"),
    }
}

#[test]
fn test_invalid_configuration() {
    let temp = tempdir().unwrap();

    // Test invalid heap size
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        heap_size_mb: 0,
        simulation: true,
        ..Default::default()
    };
    let enclave = TeeEnclave::new(config);
    let result = enclave.initialize();
    assert!(result.is_err());

    // Test invalid TCS count
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        tcs_count: 0,
        simulation: true,
        ..Default::default()
    };
    let enclave = TeeEnclave::new(config);
    let result = enclave.initialize();
    assert!(result.is_err());
}

#[test]
fn test_debug_mode_restriction() {
    let temp = tempdir().unwrap();

    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        debug_mode: true,
        simulation: false, // Production mode
        allow_debug_in_production: false,
        ..Default::default()
    };
    let enclave = TeeEnclave::new(config);
    let result = enclave.initialize();
    assert!(result.is_err());

    // Allow debug mode
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        debug_mode: true,
        simulation: false,
        allow_debug_in_production: true,
        ..Default::default()
    };
    let enclave = TeeEnclave::new(config);
    // Will still fail in simulation mode without SGX device, but not due to debug restriction
    // Just check the error is NOT about debug mode
    let result = enclave.initialize();
    if let Err(e) = result {
        let msg = e.to_string();
        assert!(!msg.contains("Debug mode not allowed"));
    }
}

#[cfg(feature = "tee-sgx")]
#[test]
fn test_sgx_hardware_mode_fails_closed_without_verified_evidence() {
    let temp = tempdir().unwrap();
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: false,
        ..Default::default()
    };

    let enclave = TeeEnclave::new(config);
    let err = enclave
        .initialize()
        .expect_err("hardware mode must fail closed without verified SGX quote evidence");

    match err {
        TeeError::EnclaveInitError { error, .. } => {
            assert_eq!(error, EnclaveInitError::HardwareUnavailable);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[cfg(feature = "tee-sgx")]
#[test]
fn test_sgx_hardware_mode_accepts_real_evidence_when_opted_in() {
    if std::env::var("NEO_TEE_RUN_REAL_SGX_TEST").as_deref() != Ok("1") {
        // Opt-in only: requires operator-provided real SGX quote + sealing key evidence.
        return;
    }

    let temp = tempdir().unwrap();
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: false,
        ..Default::default()
    };

    let enclave = TeeEnclave::new(config);
    let init = enclave.initialize().expect(
        "real SGX test requires valid evidence (NEO_TEE_SGX_QUOTE_PATH + NEO_TEE_SGX_SEALING_KEY_PATH/HEX)",
    );
    assert!(init.hardware_attestation_available);
    assert!(enclave.is_ready());
}

#[test]
fn test_mrenclave_verification() {
    let temp = tempdir().unwrap();
    let expected = [0x42u8; 32];

    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true, // Simulation mode skips verification
        expected_mrenclave: Some(expected),
        ..Default::default()
    };

    let enclave = TeeEnclave::new(config);
    enclave.initialize().unwrap();

    // Correct MRENCLAVE should pass
    assert!(enclave.verify_mrenclave(&expected).is_ok());

    // Wrong MRENCLAVE should fail
    let wrong = [0x00u8; 32];
    let result = enclave.verify_mrenclave(&wrong);
    assert!(result.is_err());
    match result.unwrap_err() {
        TeeError::MrEnclaveMismatch { .. } => {}
        _ => panic!("Expected MrEnclaveMismatch error"),
    }
}

#[test]
fn test_mrsigner_verification() {
    let temp = tempdir().unwrap();
    let expected = [0x42u8; 32];

    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true,
        expected_mrsigner: Some(expected),
        ..Default::default()
    };

    let enclave = TeeEnclave::new(config);
    enclave.initialize().unwrap();

    // Correct MRSIGNER should pass
    assert!(enclave.verify_mrsigner(&expected).is_ok());

    // Wrong MRSIGNER should fail
    let wrong = [0x00u8; 32];
    let result = enclave.verify_mrsigner(&wrong);
    assert!(result.is_err());
    match result.unwrap_err() {
        TeeError::MrSignerMismatch { .. } => {}
        _ => panic!("Expected MrSignerMismatch error"),
    }
}

#[test]
fn test_operations_before_init() {
    let temp = tempdir().unwrap();
    let config = EnclaveConfig {
        sealed_data_path: temp.path().to_path_buf(),
        simulation: true,
        ..Default::default()
    };

    let enclave = TeeEnclave::new(config);

    // Operations should fail before initialization
    assert!(enclave.increment_counter().is_err());
    assert!(enclave.current_counter().is_err());
}

#[test]
fn test_config_validation() {
    // Valid config
    let config = EnclaveConfig {
        heap_size_mb: 256,
        tcs_count: 4,
        ..Default::default()
    };
    assert!(config.validate().is_ok());

    // Invalid heap size (too large)
    let config = EnclaveConfig {
        heap_size_mb: 5000,
        ..Default::default()
    };
    assert!(config.validate().is_err());

    // Invalid TCS count
    let config = EnclaveConfig {
        tcs_count: 300,
        ..Default::default()
    };
    assert!(config.validate().is_err());
}

#[test]
fn cvm_ephemeral_session_key_binds_to_verified_quote_and_fails_closed() {
    use crate::tee::providers::{
        EphemeralSessionBinding, SecurityTier, TeeBackend, TeeCapabilities, TeeEvidencePolicy,
        TeeMeasurement, TeeProvider, bind_ephemeral_session_key,
    };
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use zeroize::Zeroizing;

    struct MockCvmProvider {
        available: bool,
        verified: bool,
        corrupt_report_data: bool,
        tier: SecurityTier,
    }

    impl TeeProvider for MockCvmProvider {
        fn backend(&self) -> TeeBackend {
            TeeBackend::IntelTdx
        }
        fn capabilities(&self) -> TeeCapabilities {
            TeeCapabilities {
                backend: TeeBackend::IntelTdx,
                security_tier: self.tier,
                supported_clouds: Vec::new(),
                hardware_attested_capable: self.tier.is_hardware(),
                device_detected: self.available,
                supports_fresh_quote: self.available,
                probed_paths: Vec::new(),
                notes: String::new(),
            }
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn derive_sealing_key(&self, _sealed_data_path: &Path) -> TeeResult<Zeroizing<[u8; 32]>> {
            Err(TeeError::FeatureNotEnabled("no persistent key".to_string()))
        }
        fn verify_evidence(
            &self,
            _evidence: &[u8],
            _policy: &TeeEvidencePolicy,
        ) -> TeeResult<TeeMeasurement> {
            Err(TeeError::FeatureNotEnabled("unused".to_string()))
        }
        fn attest(&self, report_data: &[u8; 64]) -> TeeResult<TeeMeasurement> {
            let mut rd = report_data.to_vec();
            if self.corrupt_report_data {
                rd[0] ^= 0xFF;
            }
            Ok(TeeMeasurement {
                backend: TeeBackend::IntelTdx,
                security_tier: self.tier,
                report_data: rd,
                primary_measurement: vec![0xAB; 48],
                secondary_measurements: BTreeMap::new(),
                svn: Some(3),
                debug: false,
                raw_evidence: Some(vec![0x01; 16]),
                aux_blob: None,
                timestamp_secs: None,
                crypto_chain_verified: self.verified,
                platform_claims: BTreeMap::new(),
            })
        }
        fn init_ephemeral_session_key(&self) -> TeeResult<EphemeralSessionBinding> {
            bind_ephemeral_session_key(self)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cfg = |allow_ephemeral_cvm_key| EnclaveConfig {
        backend: TeeBackend::IntelTdx,
        sealed_data_path: dir.path().to_path_buf(),
        allow_ephemeral_cvm_key,
        ..EnclaveConfig::default()
    };

    // 1. Default (allow_ephemeral_cvm_key = false) stays fail-closed.
    let p_ok = Arc::new(MockCvmProvider {
        available: true,
        verified: true,
        corrupt_report_data: false,
        tier: SecurityTier::HardwareConfidentialVm,
    });
    assert!(
        TeeEnclave::new_with_provider(cfg(false), p_ok.clone())
            .initialize()
            .is_err()
    );

    // 2. Opt-in happy path binds a CSPRNG key into verified quote report_data.
    let enclave = TeeEnclave::new_with_provider(cfg(true), p_ok);
    enclave.initialize().expect("verified CVM starts cleanly");
    let m = enclave
        .cvm_attestation_measurement()
        .expect("binding measurement stored");
    assert!(m.crypto_chain_verified);
    assert_eq!(m.report_data.len(), 64);

    // 3. Off-hardware, unverified chain, mismatched report_data, and software tier all fail closed.
    for bad in [
        MockCvmProvider {
            available: false,
            verified: true,
            corrupt_report_data: false,
            tier: SecurityTier::HardwareConfidentialVm,
        },
        MockCvmProvider {
            available: true,
            verified: false,
            corrupt_report_data: false,
            tier: SecurityTier::HardwareConfidentialVm,
        },
        MockCvmProvider {
            available: true,
            verified: true,
            corrupt_report_data: true,
            tier: SecurityTier::HardwareConfidentialVm,
        },
        MockCvmProvider {
            available: true,
            verified: true,
            corrupt_report_data: false,
            tier: SecurityTier::Software,
        },
    ] {
        assert!(
            TeeEnclave::new_with_provider(cfg(true), Arc::new(bad))
                .initialize()
                .is_err()
        );
    }
}
