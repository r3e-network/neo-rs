use super::*;
use neo_cryptography::Hex;
use tempfile::tempdir;

#[test]
fn software_backend_never_reports_hardware_attested_even_in_release_config() {
    let temp = tempdir().unwrap();
    let cfg = EnclaveConfig {
        backend: crate::tee::TeeBackend::Software,
        sealed_data_path: temp.path().to_path_buf(),
        debug_mode: false,
        heap_size_mb: 64,
        tcs_count: 1,
        simulation: false,
        allow_debug_in_production: false,
        expected_mrenclave: None,
        expected_mrsigner: None,
        min_isv_svn: 0,
        allow_ephemeral_cvm_key: false,
    };
    let enclave = Arc::new(TeeEnclave::new(cfg));
    enclave.initialize().expect("software TEE initializes");
    let mempool =
        TeeMempool::new(enclave.clone(), TeeMempoolConfig::default()).expect("software mempool");
    let wallet_provider = TeeWalletProvider::new(enclave.clone()).expect("software wallet");
    let attestation = AttestationService::new(enclave.clone()).expect("software attestation");
    let runtime = TeeRuntime {
        enclave,
        wallet_provider,
        mempool,
        attestation,
        privacy: None,
        intake_kem: None,
    };
    assert!(
        !runtime.hardware_attested(),
        "Software backend MUST never report hardware_attested() == true even when debug_mode=false and simulation=false"
    );
}

#[test]
fn test_tee_runtime_creation() {
    let temp = tempdir().unwrap();
    let runtime = TeeRuntime::new(temp.path().to_path_buf(), "batched", 1000);

    #[cfg(feature = "tee-sgx")]
    {
        match runtime {
            Err(err) => {
                std::assert_matches!(
                    err,
                    crate::tee::TeeError::EnclaveInitError { .. },
                    "unexpected error: {err}"
                );
            }
            Ok(_) => {
                panic!("tee-sgx should fail closed without verified SGX evidence");
            }
        }
    }

    #[cfg(not(feature = "tee-sgx"))]
    {
        let runtime = runtime.expect("TEE runtime should initialize in simulation mode");
        assert!(runtime.enclave.is_ready());
        // Test builds run a simulated debug enclave, which is never a
        // hardware attestation.
        assert!(!runtime.hardware_attested());
    }
}

#[test]
fn test_tee_runtime_startup_self_checks() {
    let temp = tempdir().unwrap();
    let runtime = TeeRuntime::new(temp.path().to_path_buf(), "batched", 1000);

    #[cfg(feature = "tee-sgx")]
    {
        match runtime {
            Err(err) => {
                std::assert_matches!(
                    err,
                    crate::tee::TeeError::EnclaveInitError { .. },
                    "unexpected error: {err}"
                );
            }
            Ok(_) => {
                panic!("tee-sgx should fail closed without verified SGX evidence");
            }
        }
    }

    #[cfg(not(feature = "tee-sgx"))]
    {
        let runtime = runtime.expect("TEE runtime should initialize in simulation mode");
        runtime
            .run_startup_self_checks()
            .expect("TEE startup self-checks should pass");
    }
}

#[test]
fn test_pinned_sgx_identity_parses_and_rejects_invalid_values() {
    assert!(!pinned_sgx_identity(|_| None).unwrap().is_pinned());

    let pins = pinned_sgx_identity(|name| match name {
        ENV_SGX_EXPECTED_MRENCLAVE => Some("ab".repeat(32)),
        ENV_SGX_MIN_ISV_SVN => Some(" 3 ".to_owned()),
        _ => None,
    })
    .unwrap();
    assert!(pins.is_pinned());
    assert_eq!(pins.mrenclave, Some([0xab; 32]));
    assert_eq!(pins.mrsigner, None);
    assert_eq!(pins.min_isv_svn, 3);

    for (name, value) in [
        (ENV_SGX_EXPECTED_MRENCLAVE, "ab".to_owned()),
        (ENV_SGX_EXPECTED_MRSIGNER, "zz".repeat(32)),
        (ENV_SGX_MIN_ISV_SVN, "0".to_owned()),
        (ENV_SGX_MIN_ISV_SVN, "two".to_owned()),
    ] {
        assert!(
            pinned_sgx_identity(|probe| (probe == name).then(|| value.clone())).is_err(),
            "{name}={value:?} must fail closed"
        );
    }
}

#[test]
fn test_ordering_policy_parsing() {
    std::assert_matches!(
        parse_ordering_policy("fcfs"),
        FairOrderingPolicy::FirstComeFirstServed
    );
    std::assert_matches!(
        parse_ordering_policy("batched"),
        FairOrderingPolicy::BatchedRandom { .. }
    );
    std::assert_matches!(
        parse_ordering_policy("commit-reveal"),
        FairOrderingPolicy::CommitReveal { .. }
    );
}

#[cfg(feature = "tee-sgx")]
#[test]
fn test_tee_runtime_creation_with_real_sgx_evidence_when_opted_in() {
    if std::env::var("NEO_TEE_RUN_REAL_SGX_TEST").as_deref() != Ok("1") {
        return;
    }

    let temp = tempdir().unwrap();
    let runtime = TeeRuntime::new(temp.path().to_path_buf(), "batched", 1000)
        .expect("real SGX mode requires valid quote + sealing evidence");
    runtime
        .run_startup_self_checks()
        .expect("TEE startup self-checks should pass with real SGX evidence");
}

// ------------------------------------------------------------------
// Privacy mode (strictly opt-in) — default-off and enabled-on behavior
// ------------------------------------------------------------------

// The privacy tests below are the only users of these types, and every one of
// them compiles only when `tee-sgx` is off, so the import is gated the same way.
#[cfg(not(feature = "tee-sgx"))]
use crate::tee_mempool::{ContentState, MODE_TEE_SEALED_KEY, MempoolCiphertext};

#[test]
fn privacy_encryption_resolve_validates_fail_closed() {
    assert!(matches!(
        PrivacyEncryption::resolve("tee_sealed_key", None, None, false).unwrap(),
        PrivacyEncryption::TeeSealedKey
    ));

    let err = PrivacyEncryption::resolve("committee_key", None, None, false).unwrap_err();
    assert!(err.contains("committee_epoch_key_hex"), "unexpected: {err}");

    let err = PrivacyEncryption::resolve("committee_key", Some("zz"), None, false).unwrap_err();
    assert!(err.contains("hex"), "unexpected: {err}");

    let k31 = "ab".repeat(31);
    let err = PrivacyEncryption::resolve("committee_key", Some(&k31), None, false).unwrap_err();
    assert!(err.contains("32 bytes"), "unexpected: {err}");

    let k33 = "ab".repeat(33);
    let err = PrivacyEncryption::resolve("committee_key", Some(&k33), None, false).unwrap_err();
    assert!(err.contains("32 bytes"), "unexpected: {err}");

    let k32 = "ab".repeat(32);
    match PrivacyEncryption::resolve("committee_key", Some(&k32), Some(5), false).unwrap() {
        PrivacyEncryption::CommitteeKey { epoch_id, .. } => assert_eq!(epoch_id, 5),
        other => panic!("unexpected mode: {other:?}"),
    }

    let err = PrivacyEncryption::resolve("bogus", Some(&k32), Some(5), false).unwrap_err();
    assert!(err.contains("unknown encryption_mode"), "unexpected: {err}");
    match PrivacyEncryption::resolve("ml_kem_768", None, Some(12), false).unwrap() {
        PrivacyEncryption::MlKem768 { epoch_id } => assert_eq!(epoch_id, 12),
        other => panic!("expected MlKem768, got {other:?}"),
    }
}

#[test]
fn ml_kem_768_intake_key_persists_across_tee_runtime_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let env = TeeRuntimeEnv {
        backend: Some("software".to_string()),
        allow_simulation: true,
        ..TeeRuntimeEnv::default()
    };
    let privacy = PrivacyEncryption::MlKem768 { epoch_id: 7 };
    let rt1 = TeeRuntime::with_privacy_and_env(
        dir.path().to_path_buf(),
        "fifo",
        64,
        privacy.clone(),
        &env,
    )
    .expect("rt1");
    let pk1 = rt1
        .intake_kem()
        .expect("intake kem")
        .public_key_bytes()
        .expect("ml-kem pk");
    assert_eq!(pk1.len(), 1184);
    drop(rt1);

    let rt2 =
        TeeRuntime::with_privacy_and_env(dir.path().to_path_buf(), "fifo", 64, privacy, &env)
            .expect("rt2");
    let pk2 = rt2
        .intake_kem()
        .expect("intake kem")
        .public_key_bytes()
        .expect("ml-kem pk");
    assert_eq!(pk1, pk2, "ML-KEM-768 public key must survive restart");

    // Rotating epoch_id generates a fresh distinct keypair.
    let rt3 = TeeRuntime::with_privacy_and_env(
        dir.path().to_path_buf(),
        "fifo",
        64,
        PrivacyEncryption::MlKem768 { epoch_id: 8 },
        &env,
    )
    .expect("rt3");
    let pk3 = rt3
        .intake_kem()
        .expect("intake kem")
        .public_key_bytes()
        .expect("ml-kem pk");
    assert_ne!(pk1, pk3, "epoch rotation must generate a fresh keypair");
}

#[test]
fn privacy_encryption_debug_redacts_secret() {
    let secret = [0x5Au8; 32];
    let mode = PrivacyEncryption::CommitteeKey {
        epoch_id: 42,
        secret: zeroize::Zeroizing::new(secret),
    };

    let rendered = format!("{mode:?}");
    assert!(rendered.contains("[REDACTED]"), "unexpected: {rendered}");
    assert!(rendered.contains("42"), "unexpected: {rendered}");
    assert!(!rendered.contains("90, 90"), "secret leaked: {rendered}");
    assert!(
        !rendered.contains(&Hex::encode(secret)),
        "secret leaked: {rendered}"
    );

    assert_eq!(
        format!("{:?}", PrivacyEncryption::TeeSealedKey),
        "TeeSealedKey"
    );
}

#[cfg(not(feature = "tee-sgx"))]
#[test]
fn privacy_mode_tee_sealed_stores_only_ciphertext() {
    let temp = tempdir().unwrap();
    let runtime = TeeRuntime::with_privacy(
        temp.path().to_path_buf(),
        "fcfs",
        1000,
        PrivacyEncryption::TeeSealedKey,
    )
    .expect("TEE runtime with tee-sealed privacy");

    assert!(runtime.privacy_enabled());
    assert!(runtime.intake_kem().is_some());

    let tx_hash = [3u8; 32];
    let payload = b"privacy-encrypted-intake".to_vec();
    runtime
        .mempool
        .add_transaction(tx_hash, payload.clone(), 1_000, 0, [7u8; 20])
        .unwrap();

    // Host-visible storage is only the ciphertext envelope, never the
    // plaintext payload.
    let stored = runtime
        .mempool
        .get_transaction(&tx_hash)
        .expect("stored entry");
    let envelope =
        MempoolCiphertext::decode(&stored).expect("stored bytes are a ciphertext envelope");
    assert_eq!(envelope.mode, MODE_TEE_SEALED_KEY);
    assert!(
        !stored
            .windows(payload.len())
            .any(|w| w == payload.as_slice())
    );

    // Encrypted entries are invisible to candidate ordering until the TEE
    // decrypt state machine resolves them.
    assert!(runtime.mempool.get_ordered_hashes(10).is_empty());
    assert_eq!(
        runtime.mempool.content_state(&tx_hash),
        Some(ContentState::Encrypted)
    );

    let summary = runtime.mempool.resolve_pending();
    assert_eq!(summary.resolved, 1);
    assert_eq!(summary.rejected, 0);
    assert_eq!(runtime.mempool.get_ordered_hashes(10), vec![tx_hash]);
    assert_eq!(
        runtime
            .mempool
            .get_resolved_transaction(&tx_hash)
            .as_deref(),
        Some(payload.as_slice())
    );
}

#[cfg(not(feature = "tee-sgx"))]
#[test]
fn privacy_mode_rejected_entry_fails_closed_out_of_candidates() {
    let temp = tempdir().unwrap();
    let runtime = TeeRuntime::with_privacy(
        temp.path().to_path_buf(),
        "fcfs",
        1000,
        PrivacyEncryption::TeeSealedKey,
    )
    .expect("TEE runtime with tee-sealed privacy");

    let tx1_hash = [1u8; 32];
    let tx2_hash = [2u8; 32];
    let payload = b"privacy-rejected-entry".to_vec();

    runtime
        .mempool
        .add_transaction(tx1_hash, payload.clone(), 1_000, 0, [7u8; 20])
        .unwrap();
    runtime
        .mempool
        .add_transaction(tx2_hash, payload.clone(), 1_000, 0, [7u8; 20])
        .unwrap();

    assert_eq!(
        runtime.mempool.content_state(&tx1_hash),
        Some(ContentState::Encrypted)
    );
    assert_eq!(
        runtime.mempool.content_state(&tx2_hash),
        Some(ContentState::Encrypted)
    );

    // Simulate a partial rollback of the floor witness: tx1 burned counter
    // 1 and tx2 counter 2, so a floor of 1 still covers tx1 while tx2 is no
    // longer covered and must fail closed at decapsulation time.
    let floor = crate::tee::enclave::rollback_floor::floor_path(temp.path());
    crate::tee::enclave::rollback_floor::store(&floor, 1).expect("floor store");

    let summary = runtime.mempool.resolve_pending();
    assert_eq!(summary.resolved, 1);
    assert_eq!(summary.rejected, 1);

    // Only the resolved entry enters the candidate ordering.
    assert_eq!(runtime.mempool.get_ordered_hashes(10), vec![tx1_hash]);
    // Rejected fail closed: no plaintext is surfaced and the entry is
    // reported through the rejected list instead.
    assert_eq!(runtime.mempool.get_resolved_transaction(&tx2_hash), None);
    assert_eq!(runtime.mempool.rejected_hashes(), vec![tx2_hash]);
}

#[cfg(not(feature = "tee-sgx"))]
#[test]
fn privacy_startup_self_checks_pass_when_enabled() {
    for privacy in [
        PrivacyEncryption::TeeSealedKey,
        PrivacyEncryption::CommitteeKey {
            epoch_id: 1,
            secret: zeroize::Zeroizing::new([0x33u8; 32]),
        },
    ] {
        let temp = tempdir().unwrap();
        let runtime = TeeRuntime::with_privacy(temp.path().to_path_buf(), "batched", 1000, privacy)
            .expect("TEE runtime with privacy");
        runtime
            .run_startup_self_checks()
            .expect("privacy-mode startup self-checks pass");
    }
}
