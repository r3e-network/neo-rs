#![allow(dead_code, unused_imports)]

use super::super::*;
use super::super::{OracleService, OracleServiceSettings};
use super::*;
use crate::dedup::{DEDUP_CACHE_TTL, FINISHED_CACHE_TTL};
use crate::error::OracleServiceError;
use crate::ports::{
    OracleSigner, OracleSnapshot, OracleWallet, ResponseTxBuilder, SignatureVerifier,
    SnapshotFactory, TxRelay,
};
use crate::request::OracleRequest;
use async_trait::async_trait;
use neo_cryptography::{Crypto, ECCurve, ECPoint, Hex, Secp256r1Crypto};
use neo_primitives::{OracleResponseCode, UInt160, UInt256};
use neo_protocol::payloads::Transaction;
use neo_protocol::protocol_settings::ProtocolSettings;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

#[test]
fn submit_oracle_response_requires_a_running_service() {
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );

    let error = service
        .submit_oracle_response(sample_point(0x01), 7, vec![0u8; 64], vec![0u8; 64])
        .expect_err("a stopped service must reject submissions");

    assert!(matches!(error, OracleServiceError::Disabled));
}

#[tokio::test]
async fn process_url_rejects_unsupported_schemes_and_dispatches_neofs() {
    let service = self::service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );

    let (code, body) = service.process_url("ftp://example.com/data").await;
    assert_eq!(code, OracleResponseCode::ProtocolNotSupported);
    assert_eq!(body, "Invalid Protocol:<ftp://example.com/data>");

    // Plain HTTP is not an oracle protocol (HTTPS only).
    let (code, body) = service.process_url("http://example.com/data").await;
    assert_eq!(code, OracleResponseCode::ProtocolNotSupported);
    assert_eq!(body, "Invalid Protocol:<http://example.com/data>");

    // NeoFS is dispatched to its protocol parser rather than rejected as an
    // unsupported scheme. This malformed object identifier fails closed.
    let (code, body) = service.process_url("neofs://container/object").await;
    assert_eq!(code, OracleResponseCode::Error);
    assert!(body.is_empty());

    let mut signing_settings = test_settings(true);
    signing_settings.neofs_auto_sign_bearer = true;
    signing_settings.neofs_bearer_token = Some("dG9rZW4=".to_string());
    let signing_service = self::service(
        signing_settings,
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );
    let (code, body) = signing_service
        .process_url("neofs://container/object")
        .await;
    assert_eq!(code, OracleResponseCode::Error);
    assert!(body.is_empty());

    let (code, body) = service.process_url("").await;
    assert_eq!(code, OracleResponseCode::Error);
    assert_eq!(body, "Empty URL");

    let long = format!("https://example.com/{}", "a".repeat(2048));
    let (code, _) = service.process_url(&long).await;
    assert_eq!(code, OracleResponseCode::Error);

    // Multi-byte UTF-8 URLs whose byte length exceeds 6 mid-codepoint must not panic.
    for utf8_url in ["éééé://x", "你好世界", "🔥abcdef"] {
        let (code, _) = service.process_url(utf8_url).await;
        assert!(matches!(
            code,
            OracleResponseCode::ProtocolNotSupported | OracleResponseCode::Error
        ));
    }
}

#[tokio::test]
async fn repeated_start_and_stop_keep_lifecycle_consistent() {
    let mut snapshot = TestSnapshot::default();
    let oracle_key = sample_point(0x01);
    snapshot.oracles = vec![oracle_key.clone()];
    let service = Arc::new(self::service(
        test_settings(true),
        snapshot,
        Arc::new(TestRelay::default()),
    ));
    let wallet = Arc::new(TestWallet {
        accounts: vec![(UInt160::zero(), oracle_key)],
    });

    service.start(Arc::clone(&wallet));
    assert!(service.is_running());
    service.start(wallet);
    assert!(service.is_running());
    service.stop();
    assert!(!service.is_running());
    service.stop();
    assert!(!service.is_running());
}

#[test]
fn add_response_tx_sign_short_circuits_backup_when_primary_relays() {
    let oracle_key = sample_point(1);
    let mut snapshot = TestSnapshot {
        height: 1,
        tx_block_index: Some(1),
        oracles: vec![oracle_key.clone()],
        ..Default::default()
    };
    snapshot
        .requests
        .insert(1, sample_request(1, "https://example.com/1"));

    let relay = Arc::new(TestRelay::default());
    let svc = service(test_settings(true), snapshot.clone(), Arc::clone(&relay));
    svc.status
        .store(crate::OracleStatus::Running.as_u8(), Ordering::SeqCst);

    let tx = build_oracle_tx(&snapshot.oracles, 10, 1);
    let backup_tx = build_oracle_tx(&snapshot.oracles, 10, 2);
    let tx_data = neo_protocol::get_sign_data_vec(&tx, TEST_NETWORK).expect("tx sign data");
    let backup_data =
        neo_protocol::get_sign_data_vec(&backup_tx, TEST_NETWORK).expect("backup sign data");
    let priv_key = oracle_priv_key(1);
    let tx_sign = Secp256r1Crypto::sign(&tx_data, &priv_key)
        .expect("sign tx")
        .to_vec();
    let backup_sign = Secp256r1Crypto::sign(&backup_data, &priv_key)
        .expect("sign backup")
        .to_vec();

    svc.add_response_tx_sign(
        &snapshot,
        1,
        oracle_key,
        tx_sign,
        Some(tx.clone()),
        Some(backup_tx),
        Some(backup_sign),
    )
    .expect("add response signature");

    let relayed = relay.relayed.lock().expect("relay lock");
    assert_eq!(relayed.len(), 1, "primary relay must short-circuit backup");
    assert_eq!(relayed[0].nonce(), tx.nonce());
}

#[test]
fn add_response_tx_sign_stores_expired_primary_and_relays_backup_tx() {
    let oracle_key = sample_point(1);
    let mut snapshot = TestSnapshot {
        height: 10,
        tx_block_index: Some(10),
        oracles: vec![oracle_key.clone()],
        ..Default::default()
    };
    snapshot
        .requests
        .insert(1, sample_request(1, "https://example.com/1"));

    let relay = Arc::new(TestRelay::default());
    let svc = service(test_settings(true), snapshot.clone(), Arc::clone(&relay));
    svc.status
        .store(crate::OracleStatus::Running.as_u8(), Ordering::SeqCst);

    // Primary tx already expired at height 10 (`valid_until_block = 5 <= 10`),
    // while backup_tx has a valid future `valid_until_block = 20`.
    let expired_tx = build_oracle_tx(&snapshot.oracles, 5, 11);
    let backup_tx = build_oracle_tx(&snapshot.oracles, 20, 12);
    let tx_data = neo_protocol::get_sign_data_vec(&expired_tx, TEST_NETWORK).expect("tx data");
    let backup_data =
        neo_protocol::get_sign_data_vec(&backup_tx, TEST_NETWORK).expect("backup data");
    let priv_key = oracle_priv_key(1);
    let tx_sign = Secp256r1Crypto::sign(&tx_data, &priv_key)
        .expect("sign expired tx")
        .to_vec();
    let backup_sign = Secp256r1Crypto::sign(&backup_data, &priv_key)
        .expect("sign backup tx")
        .to_vec();

    svc.add_response_tx_sign(
        &snapshot,
        1,
        oracle_key,
        tx_sign,
        Some(expired_tx),
        Some(backup_tx.clone()),
        Some(backup_sign),
    )
    .expect("expired primary tx must still allow storing backup tx");

    let relayed = relay.relayed.lock().expect("relay lock");
    assert_eq!(relayed.len(), 1, "valid backup tx should be relayed");
    assert_eq!(relayed[0].nonce(), backup_tx.nonce());
}

#[test]
fn retry_one_local_failure_only_for_the_still_authorized_request() {
    use neo_primitives::{InventoryType, VerifyResult};
    use neo_protocol::{chain_events::RelayOutcome, payloads::TransactionAttribute};
    for (scenario, result, retry) in [
        ("local", VerifyResult::LocalFailure, true),
        ("policy", VerifyResult::PolicyFail, false),
        ("invalid", VerifyResult::Invalid, false),
        ("duplicate", VerifyResult::AlreadyInPool, false),
        ("received", VerifyResult::Succeed, false),
        ("stopped", VerifyResult::LocalFailure, false),
        ("expired", VerifyResult::LocalFailure, false),
        ("fulfilled", VerifyResult::LocalFailure, false),
        ("replacement", VerifyResult::LocalFailure, false),
        ("no_wallet", VerifyResult::LocalFailure, false),
    ] {
        let key = sample_point(1);
        let original = TestSnapshot {
            height: 2,
            oracles: vec![key.clone()],
            requests: BTreeMap::from([(7, sample_request(7, "test:local"))]),
            ..Default::default()
        };
        let mut current = original.clone();
        match scenario {
            "expired" => current.height = 10,
            "fulfilled" => current.requests.clear(),
            "replacement" => current.oracles.push(sample_point(2)),
            _ => {}
        }
        let (replies, admissions) = Admissions::channel();
        let relay = Arc::new(TestRelay::default());
        let svc = service(test_settings(true), current, relay.clone()).with_admissions(admissions);
        let signer = RecordingSigner::new(Vec::new());
        svc.set_signer(Some(signer.clone()));
        if scenario != "no_wallet" {
            svc.set_wallet(Some(Arc::new(TestWallet {
                accounts: vec![(UInt160::zero(), key.clone())],
            })));
        }
        svc.status
            .store(OracleStatus::Running.as_u8(), Ordering::SeqCst);
        let mut tx = build_oracle_tx(&original.oracles, 10, 42);
        tx.set_attributes(vec![TransactionAttribute::oracle_response(7)]);
        let data = neo_protocol::get_sign_data_vec(&tx, TEST_NETWORK).unwrap();
        let signature = Secp256r1Crypto::sign(&data, &oracle_priv_key(1)).unwrap();
        let signs = BTreeMap::from([(key, signature.to_vec())]);
        assert!(svc.check_tx_sign(&original, &tx, &signs));
        let send = |result| {
            replies
                .try_send(RelayOutcome {
                    inventory_type: InventoryType::Transaction,
                    hash: tx.hash(),
                    block_index: None,
                    result,
                })
                .unwrap();
        };
        svc.retry_local_failures();
        assert_eq!(svc.progress().unconfirmed, 1);
        send(result);
        // A health read can consume the reply before the next scan.
        assert_eq!(svc.progress().unconfirmed, 0);
        if scenario == "stopped" {
            svc.stop();
        }
        svc.retry_local_failures();
        if retry {
            send(VerifyResult::LocalFailure);
            svc.retry_local_failures();
        }
        let sent = relay.relayed.lock().unwrap();
        assert_eq!(sent.len(), 1 + usize::from(retry), "{scenario}");
        if retry {
            assert_eq!(
                sent[0].try_to_bytes().unwrap(),
                sent[1].try_to_bytes().unwrap()
            );
            assert_eq!(svc.progress().not_admitted, 2);
        }
        assert_eq!(svc.progress().retries_queued, u64::from(retry));
        assert_eq!(signer.call_count.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn check_tx_sign_ignores_non_designated_oracle_signatures() {
    let designated: Vec<ECPoint> = (1..=4).map(sample_point).collect();
    let outsider = sample_point(99);
    let snapshot = TestSnapshot {
        height: 1,
        oracles: designated.clone(),
        ..Default::default()
    };

    let relay = Arc::new(TestRelay::default());
    let svc = service(test_settings(true), snapshot.clone(), Arc::clone(&relay));
    let tx = build_oracle_tx(&designated, 10, 42);
    let tx_data = neo_protocol::get_sign_data_vec(&tx, TEST_NETWORK).expect("tx sign data");

    // 2 designated signatures + 1 non-designated outsider signature < threshold (3).
    let mut signs = BTreeMap::new();
    for i in 1..=2u8 {
        signs.insert(
            sample_point(i),
            Secp256r1Crypto::sign(&tx_data, &oracle_priv_key(i))
                .expect("sign")
                .to_vec(),
        );
    }
    signs.insert(
        outsider,
        Secp256r1Crypto::sign(&tx_data, &oracle_priv_key(99))
            .expect("sign outsider")
            .to_vec(),
    );

    assert!(!svc.check_tx_sign(&snapshot, &tx, &signs));
    assert_eq!(svc.progress().relay_queued, 0);
    assert!(relay.relayed.lock().expect("relay lock").is_empty());

    // Adding the 3rd designated signature meets threshold and relays.
    signs.insert(
        sample_point(3),
        Secp256r1Crypto::sign(&tx_data, &oracle_priv_key(3))
            .expect("sign 3")
            .to_vec(),
    );
    assert!(svc.check_tx_sign(&snapshot, &tx, &signs));
    assert_eq!(svc.progress().relay_queued, 1);
    assert_eq!(relay.relayed.lock().expect("relay lock").len(), 1);
}

#[tokio::test]
async fn stop_clears_in_flight_dedup_state() {
    let mut snapshot = TestSnapshot::default();
    let oracle_key = sample_point(1);
    snapshot.oracles = vec![oracle_key.clone()];
    let svc = Arc::new(service(
        test_settings(true),
        snapshot,
        Arc::new(TestRelay::default()),
    ));
    let wallet = Arc::new(TestWallet {
        accounts: vec![(UInt160::zero(), oracle_key)],
    });

    svc.start(wallet);
    assert!(!svc.is_duplicate_request(1));
    assert_eq!(svc.in_flight_count(), 1);

    svc.stop();
    assert_eq!(svc.in_flight_count(), 0);
    assert!(!svc.is_duplicate_request(1));
}

#[test]
fn add_response_tx_sign_allows_disallowed_url_so_forbidden_settles_on_chain() {
    let designated: Vec<ECPoint> = (1..=4).map(sample_point).collect();
    let mut snapshot = TestSnapshot {
        height: 1,
        oracles: designated.clone(),
        ..Default::default()
    };
    // Request URL points to private loopback (blocked by allow_private_urls = false).
    snapshot
        .requests
        .insert(7, sample_request(7, "https://127.0.0.1/private"));
    snapshot.tx_block_index = Some(0);

    let mut settings = test_settings(false);
    settings.allow_private_host = false;
    assert!(crate::security::is_internal_ip(
        "127.0.0.1".parse().expect("loopback ip")
    ));

    let relay = Arc::new(TestRelay::default());
    let svc = service(settings, snapshot.clone(), Arc::clone(&relay));
    let response_tx = build_oracle_tx(&designated, 10, 7);
    let tx_data = neo_protocol::get_sign_data_vec(&response_tx, TEST_NETWORK).expect("sign data");
    let sign = Secp256r1Crypto::sign(&tx_data, &oracle_priv_key(1))
        .expect("sign")
        .to_vec();

    svc.add_response_tx_sign(
        &snapshot,
        7,
        sample_point(1),
        sign,
        Some(response_tx.clone()),
        Some(response_tx),
        Some(vec![0u8; 64]),
    )
    .expect("disallowed URLs must still queue and aggregate Forbidden response signatures");
    assert_eq!(svc.pending_queue_size(), 1);
}

#[test]
fn apply_oracle_filter_maps_oversized_filter_result_to_response_too_large_and_jpath_limits_to_error()
 {
    let large_pair = format!(r#"["{}","{}"]"#, "A".repeat(40_000), "B".repeat(40_000));
    let (code, body) = super::super::processing::apply_oracle_filter(
        OracleResponseCode::Success,
        &large_pair,
        Some("$[*]"),
        99,
    );
    assert_eq!(code, OracleResponseCode::ResponseTooLarge);
    assert!(body.is_empty());

    // JPath maxObjects/maxDepth and syntax failures map to OracleResponseCode::Error (C# parity).
    let big_body = format!(r#"[[[[["{}"]]]]]"#, "A".repeat(65_500));
    let fanout_100k = format!("${}", "[0,0,0,0,0,0,0,0,0,0]".repeat(5));
    let (code, body) = super::super::processing::apply_oracle_filter(
        OracleResponseCode::Success,
        &big_body,
        Some(&fanout_100k),
        99,
    );
    assert_eq!(code, OracleResponseCode::Error);
    assert!(body.is_empty());

    let (code, body) = super::super::processing::apply_oracle_filter(
        OracleResponseCode::Success,
        "{}",
        Some("$.[bad"),
        99,
    );
    assert_eq!(code, OracleResponseCode::Error);
    assert!(body.is_empty());
}

#[tokio::test]
async fn handle_committing_with_snapshot_uses_committing_snapshot_to_stop_revoked_oracle() {
    let mut store_snapshot = TestSnapshot::default();
    let oracle_key = sample_point(1);
    store_snapshot.oracles = vec![oracle_key.clone()];
    let mut settings = test_settings(false);
    settings.network = TEST_NETWORK;

    let svc = Arc::new(service(
        settings,
        store_snapshot,
        Arc::new(TestRelay::default()),
    ));
    let wallet = Arc::new(TestWallet {
        accounts: vec![(UInt160::zero(), oracle_key)],
    });
    svc.start(wallet);
    assert_eq!(svc.status(), OracleStatus::Running);

    // Committing snapshot revokes all oracles, even though the pre-commit store
    // snapshot still designates `sample_point(1)`.
    let mut committing_snapshot = TestSnapshot::default();
    committing_snapshot.oracles.clear();

    svc.handle_committing_with_snapshot(TEST_NETWORK, &committing_snapshot);
    assert_eq!(svc.status(), OracleStatus::Stopped);
}

#[test]
fn enable_pending_journal_recovers_unresolved_transaction_across_restart() {
    let dir = std::env::temp_dir().join(format!(
        "neo-oracle-svc-journal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("pending.jsonl");

    let tx = build_oracle_tx(&[sample_point(1)], 100, 7);
    let mut trailing_tx_bytes = tx.to_bytes();
    trailing_tx_bytes.push(0x99);
    let journal = crate::service::pending_journal::PendingOracleJournal::open(&path).expect("open");
    journal
        .record(crate::service::pending_journal::PendingOracleRecord {
            request_id: 42,
            url: "https://example.com/data".to_string(),
            tx_bytes: tx.to_bytes(),
        })
        .expect("record");
    journal
        .record(crate::service::pending_journal::PendingOracleRecord {
            request_id: 43,
            url: "https://example.com/corrupt".to_string(),
            tx_bytes: trailing_tx_bytes,
        })
        .expect("record corrupt");
    drop(journal);

    let svc = service(
        test_settings(false),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );
    let recovered = svc.enable_pending_journal(&path).expect("enable");
    assert_eq!(recovered, 1);
    assert_eq!(svc.pending_journal_count(), 1);
    assert!(svc.pending_queue.lock().contains_key(&42));
    assert!(!svc.pending_queue.lock().contains_key(&43));

    // When request 42 disappears from chain, sync prunes both memory and journal.
    svc.sync_pending_queue_with_requests(&[]);
    assert!(svc.pending_queue.lock().is_empty());
    assert_eq!(svc.pending_journal_count(), 0);
    drop(svc);

    let reopened =
        crate::service::pending_journal::PendingOracleJournal::open(&path).expect("reopen");
    assert!(reopened.pending_records().is_empty());
    drop(reopened);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn auto_start_retries_only_committed_designations_and_respects_explicit_stops() {
    let key = sample_point(1);
    let mut settings = test_settings(false);
    settings.auto_start = true;
    let designated = TestSnapshot {
        oracles: vec![key.clone()],
        ..Default::default()
    };
    let svc = Arc::new(service(
        settings,
        designated.clone(),
        Arc::new(TestRelay::default()),
    ));
    svc.set_self_ref();
    let wallet = Arc::new(TestWallet {
        accounts: vec![(UInt160::zero(), key)],
    });
    svc.handle_wallet_changed(Some(wallet.clone()));
    assert!(svc.is_running());
    assert!(!svc.ready_for(&designated.oracles));
    svc.set_signer(Some(RecordingSigner::new(vec![0x42; 64])));
    assert!(svc.ready_for(&designated.oracles));
    let revoked = TestSnapshot {
        oracles: vec![sample_point(2)],
        ..Default::default()
    };
    assert!(!svc.ready_for(&revoked.oracles));
    svc.handle_committing_with_snapshot(TEST_NETWORK + 1, &revoked);
    assert!(svc.is_running());
    svc.handle_committing_with_snapshot(TEST_NETWORK, &revoked);
    assert!(!svc.is_running());
    // Model the old worker observing cancellation on a different executor
    // thread after the lifecycle callback has recorded a suspension.
    svc.clone().process_requests_loop(svc.generation()).await;
    assert_eq!(svc.status(), OracleStatus::Unstarted);
    svc.handle_committing_with_snapshot(TEST_NETWORK, &designated);
    svc.handle_committed(TEST_NETWORK + 1);
    assert!(!svc.is_running());
    // A real database commit may complete on a non-Tokio worker.
    let worker = svc.clone();
    std::thread::spawn(move || worker.handle_committed(TEST_NETWORK))
        .join()
        .unwrap();
    assert!(svc.is_running());
    svc.stop();
    svc.handle_committed(TEST_NETWORK);
    assert_eq!(svc.status(), OracleStatus::Stopped);
    svc.handle_wallet_changed(Some(wallet));
    assert!(svc.is_running());
    svc.handle_wallet_changed(None);
    svc.handle_committed(TEST_NETWORK);
    assert_eq!(svc.status(), OracleStatus::Stopped);
}

#[test]
fn completed_journaled_request_with_response_tx_is_removed_from_log() {
    let oracle_key = sample_point(1);
    let mut snapshot = TestSnapshot {
        height: 10,
        tx_block_index: Some(10),
        oracles: vec![oracle_key.clone()],
        ..Default::default()
    };
    snapshot
        .requests
        .insert(1, sample_request(1, "https://example.com/1"));

    let dir = std::env::temp_dir().join(format!("neo-oracle-jfix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("oracle-pending.log");

    let relay = Arc::new(TestRelay::default());
    let svc = service(test_settings(true), snapshot.clone(), Arc::clone(&relay));
    svc.enable_pending_journal(&path).expect("enable journal");

    let tx = build_oracle_tx(&snapshot.oracles, 20, 41);
    let backup_tx = build_oracle_tx(&snapshot.oracles, 20, 42);
    let journal = svc.pending_journal.read().clone().expect("journal");
    journal
        .record(crate::service::pending_journal::PendingOracleRecord {
            request_id: 1,
            url: "https://example.com/1".to_string(),
            tx_bytes: tx.to_bytes(),
        })
        .expect("seed journal");
    assert!(journal.contains(1));

    let tx_data = neo_protocol::get_sign_data_vec(&tx, TEST_NETWORK).expect("tx data");
    let backup_data =
        neo_protocol::get_sign_data_vec(&backup_tx, TEST_NETWORK).expect("backup data");
    let priv_key = oracle_priv_key(1);
    let tx_sign = Secp256r1Crypto::sign(&tx_data, &priv_key)
        .expect("sign tx")
        .to_vec();
    let backup_sign = Secp256r1Crypto::sign(&backup_data, &priv_key)
        .expect("sign backup")
        .to_vec();

    svc.add_response_tx_sign(
        &snapshot,
        1,
        oracle_key,
        tx_sign,
        Some(tx),
        Some(backup_tx),
        Some(backup_sign),
    )
    .expect("complete quorum");

    assert!(!journal.contains(1));
    drop(journal);
    drop(svc);
    let reopened =
        crate::service::pending_journal::PendingOracleJournal::open(&path).expect("reopen journal");
    assert!(reopened.pending_records().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
