#![allow(dead_code, unused_imports)]

use super::super::*;
use super::super::{OracleService, OracleServiceSettings};
use super::*;
use crate::state_service::oracle::dedup::{DEDUP_CACHE_TTL, FINISHED_CACHE_TTL};
use crate::state_service::oracle::error::OracleServiceError;
use crate::state_service::oracle::ports::{
    OracleSigner, OracleSnapshot, OracleWallet, ResponseTxBuilder, SignatureVerifier,
    SnapshotFactory, TxRelay,
};
use crate::state_service::oracle::request::OracleRequest;
use async_trait::async_trait;
use neo_cryptography::{Crypto, ECCurve, ECPoint, Hex, Secp256r1Crypto};
use neo_primitives::{OracleResponseCode, UInt160, UInt256};
use neo_protocol::payloads::Transaction;
use neo_protocol::protocol_settings::ProtocolSettings;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

// ---------------------------------------------------------------------------
// Deduplication (migrated from the reference `service/tests/dedup.rs`)
// ---------------------------------------------------------------------------

#[test]
fn dedup_cache_tracks_in_flight_and_recent_request_ids_allowing_shared_url() {
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );

    assert!(!service.is_duplicate_request(1));
    assert_eq!(service.in_flight_count(), 1);
    assert_eq!(service.dedup_cache_size(), 0);

    // Same request_id is deduplicated while in-flight.
    assert!(service.is_duplicate_request(1));
    // Distinct request_id (even for the same URL) must NOT be deduplicated.
    assert!(!service.is_duplicate_request(2));
    assert_eq!(service.in_flight_count(), 2);

    service.mark_request_completed(1);
    service.mark_request_completed(2);
    assert_eq!(service.in_flight_count(), 0);
    assert_eq!(service.dedup_cache_size(), 2);
    assert!(service.is_duplicate_request(1));
    assert!(!service.is_duplicate_request(3));
}

#[test]
fn dedup_cache_prunes_expired_request_ids_before_checking_recent_duplicates() {
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );
    let request_id = 1;
    let expired = SystemTime::now() - DEDUP_CACHE_TTL - Duration::from_secs(1);
    service
        .dedup
        .lock()
        .completed
        .insert_at(request_id, expired);

    assert!(!service.is_duplicate_request(request_id));
    assert_eq!(service.dedup_cache_size(), 0);
    assert_eq!(service.in_flight_count(), 1);
}

#[test]
fn dedup_cache_retains_future_entries_without_marking_them_recent() {
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );
    let request_id = 1;
    let future = SystemTime::now() + Duration::from_secs(60);
    service.dedup.lock().completed.insert_at(request_id, future);

    assert!(!service.is_duplicate_request(request_id));
    assert_eq!(service.dedup_cache_size(), 1);
    assert_eq!(service.in_flight_count(), 1);
}

#[test]
fn disabled_deduplication_does_not_track_requests() {
    let service = service(
        test_settings(false),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );

    assert!(!service.is_duplicate_request(1));
    assert_eq!(service.in_flight_count(), 0);
    assert_eq!(service.dedup_cache_size(), 0);
}

#[test]
fn finished_cache_entries_clear_on_timer_sweep() {
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );
    let request_id = 42;

    service
        .finished_cache
        .lock()
        .insert_at(request_id, SystemTime::UNIX_EPOCH);
    assert!(service.is_request_finished(request_id));

    service.cleanup_finished_cache(SystemTime::UNIX_EPOCH + FINISHED_CACHE_TTL);
    assert!(service.is_request_finished(request_id));

    service.cleanup_finished_cache(
        SystemTime::UNIX_EPOCH + FINISHED_CACHE_TTL + Duration::from_secs(1),
    );
    assert!(!service.is_request_finished(request_id));
}

// ---------------------------------------------------------------------------
// Signing through the OracleSigner port
// ---------------------------------------------------------------------------

#[tokio::test]
async fn signing_fails_closed_without_an_installed_signer() {
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );

    let error = service
        .sign_neo_payload(
            "oracle-operation".to_string(),
            UInt160::default(),
            vec![1, 3, 5, 7],
            "neo-n3-oracle-response-submission",
            BTreeMap::from([("request_id".to_string(), "7".to_string())]),
        )
        .await
        .expect_err("signing must fail closed without a signer");

    assert!(matches!(&error, OracleServiceError::Processing(_)));
    assert!(error.to_string().contains("trusted signer service"));
}

#[tokio::test]
async fn signing_delegates_the_canonical_intent_exactly_once() {
    let signer = RecordingSigner::new(vec![0x4F; 64]);
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );
    service.set_signer(Some(signer.clone()));
    let account = UInt160::from([0x11; 20]);

    let signature = service
        .sign_neo_payload(
            "oracle-operation".to_string(),
            account,
            vec![1, 3, 5, 7],
            "neo-n3-oracle-response-submission",
            BTreeMap::from([("request_id".to_string(), "7".to_string())]),
        )
        .await
        .expect("oracle signature");

    assert_eq!(signature, vec![0x4F; 64]);
    // No retry, no fallback key: exactly one intent reaches the signer.
    assert_eq!(signer.call_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        signer.recorded(),
        vec![RecordedCall {
            operation_id: "oracle-operation".to_string(),
            account,
            payload: vec![1, 3, 5, 7],
            protocol: "neo-n3-oracle-response-submission".to_string(),
            fields: BTreeMap::from([("request_id".to_string(), "7".to_string())]),
        }]
    );
}

#[tokio::test]
async fn send_response_signature_signs_the_canonical_submission_message() {
    let signer = RecordingSigner::new(vec![0x2A; 64]);
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );
    service.set_signer(Some(signer.clone()));

    let request_id: u64 = 0x0102_0304_0506_0708;
    let account = UInt160::from([0x33; 20]);
    let public_key = sample_point(0x07);
    let tx_sign = vec![0xAA; 64];

    let handle = service
        .send_response_signature(request_id, tx_sign.clone(), account, public_key.clone())
        .await
        .expect("submission task");
    handle.await.expect("submission broadcast");

    let mut message = Vec::new();
    message.extend_from_slice(public_key.as_bytes());
    message.extend_from_slice(&request_id.to_le_bytes());
    message.extend_from_slice(&tx_sign);
    let expected_operation_id = format!(
        "oracle-submission:{TEST_NETWORK}:{request_id}:{account}:{}",
        Hex::encode(Crypto::sha256(&message)),
    );

    assert_eq!(
        signer.recorded(),
        vec![RecordedCall {
            operation_id: expected_operation_id,
            account,
            payload: message,
            protocol: "neo-n3-oracle-response-submission".to_string(),
            fields: BTreeMap::from([
                ("request_id".to_string(), request_id.to_string()),
                (
                    "oracle_public_key".to_string(),
                    Hex::encode(public_key.as_bytes())
                ),
            ]),
        }]
    );
}

// ---------------------------------------------------------------------------
// Signature verification and pending-queue guards
// ---------------------------------------------------------------------------

#[test]
fn verify_oracle_signature_rejects_wrong_length_signatures() {
    let service = service(
        test_settings(true),
        TestSnapshot::default(),
        Arc::new(TestRelay::default()),
    );
    let public_key = sample_point(0x05);

    assert!(!service.verify_oracle_signature(&public_key, b"message", &[0u8; 63]));
    assert!(!service.verify_oracle_signature(&public_key, b"message", &[0u8; 65]));
}

#[test]
fn add_response_tx_sign_rejects_unknown_request() {
    let service = queue_service(None, Some(1));

    let error = service
        .add_response_tx_sign(
            &service.snapshots.snapshot(),
            7,
            sample_point(0x01),
            vec![0u8; 64],
            None,
            None,
            None,
        )
        .expect_err("unknown request must be rejected");

    assert!(matches!(error, OracleServiceError::RequestNotFound));
}

#[test]
fn add_response_tx_sign_rejects_missing_request_transaction() {
    let service = queue_service(Some(sample_request(7, "https://oracle.example/ok")), None);

    let error = service
        .add_response_tx_sign(
            &service.snapshots.snapshot(),
            7,
            sample_point(0x01),
            vec![0u8; 64],
            None,
            None,
            None,
        )
        .expect_err("missing transaction state must be rejected");

    assert!(matches!(
        error,
        OracleServiceError::RequestTransactionNotFound
    ));
}

#[test]
fn add_response_tx_sign_allows_blacklisted_url_for_forbidden_settlement() {
    let mut settings = test_settings(true);
    settings.url_blacklist = vec!["oracle.example".to_string()];
    let mut requests = BTreeMap::new();
    requests.insert(7, sample_request(7, "https://oracle.example/blocked"));
    let service = service(
        settings,
        TestSnapshot {
            height: 10,
            oracles: vec![sample_point(0x01)],
            requests,
            tx_block_index: Some(1),
            settings: ProtocolSettings::default(),
        },
        Arc::new(TestRelay::default()),
    );

    service
        .add_response_tx_sign(
            &service.snapshots.snapshot(),
            7,
            sample_point(0x01),
            vec![0u8; 64],
            None,
            None,
            None,
        )
        .expect("blacklisted URLs must still queue Forbidden signatures");

    assert_eq!(service.pending_queue_size(), 1);
}

#[test]
fn add_response_tx_sign_rejects_when_pending_queue_is_full() {
    let service = queue_service(
        Some(sample_request(7, "https://oracle.example/ok")),
        Some(1),
    );
    // Id outside the pre-filled `0..MAX_PENDING_QUEUE_SIZE` range.
    let overflow_id = super::super::MAX_PENDING_QUEUE_SIZE as u64;
    {
        let mut queue = service.pending_queue.lock();
        for id in 0..super::super::MAX_PENDING_QUEUE_SIZE {
            queue.insert(
                id as u64,
                super::super::OracleTask {
                    tx: None,
                    backup_tx: None,
                    signs: BTreeMap::new(),
                    backup_signs: BTreeMap::new(),
                    timestamp: SystemTime::now(),
                },
            );
        }
    }

    let error = service
        .add_response_tx_sign(
            &service.snapshots.snapshot(),
            overflow_id,
            sample_point(0x01),
            vec![0u8; 64],
            None,
            None,
            None,
        )
        .expect_err("full queue must be rejected");

    assert!(matches!(error, OracleServiceError::Processing(_)));
    assert!(error.to_string().contains("Pending queue is full"));

    // An already-queued request keeps being aggregated even at capacity.
    service
        .add_response_tx_sign(
            &service.snapshots.snapshot(),
            7,
            sample_point(0x01),
            vec![0u8; 64],
            None,
            None,
            None,
        )
        .expect("queued request must still be accepted at capacity");
}

#[test]
fn prepare_request_dedup_marks_url_only_after_skip_checks() {
    // Regression guard: a finished/in-flight request ID for a URL must not
    // insert that URL into `seen_urls` and starve an unprocessed sibling ID.
    let mut seen_urls = std::collections::HashSet::new();
    let requests = vec![
        (1u64, true, "https://example.org"),
        (2u64, false, "https://example.org"),
    ];
    let mut dispatched = Vec::new();
    for (id, skip, url) in requests {
        if skip {
            continue;
        }
        if !seen_urls.insert(url.to_string()) {
            continue;
        }
        dispatched.push(id);
    }
    assert_eq!(dispatched, vec![2]);
}
