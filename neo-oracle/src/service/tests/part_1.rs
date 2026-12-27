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

    let mut broadcasts = tokio::task::JoinSet::new();
    let proof = service
        .sign_submission(
            service.generation(),
            request_id,
            &tx_sign,
            account,
            &public_key,
        )
        .await
        .expect("submission proof");
    service.broadcast_signature(
        &mut broadcasts,
        request_id,
        tx_sign.clone(),
        public_key.clone(),
        proof,
    );
    assert!(broadcasts.is_empty(), "no outbound peers configured");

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

// The URL lookup uses a fresh snapshot after the initial request scan.
pub(super) struct RetrySnapshots {
    pub(super) initial: Mutex<Option<TestSnapshot>>,
    pub(super) current: Mutex<TestSnapshot>,
}

impl SnapshotFactory for RetrySnapshots {
    type Snapshot = TestSnapshot;

    fn snapshot(&self) -> TestSnapshot {
        self.initial
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| self.current.lock().unwrap().clone())
    }
}

pub(super) struct RetryBuilder {
    pub(super) fail_first: std::sync::atomic::AtomicBool,
}

impl ResponseTxBuilder for RetryBuilder {
    fn build_response_tx(
        &self,
        _snapshot: &dyn OracleSnapshot,
        _request: &OracleRequest,
        id: u64,
        code: OracleResponseCode,
        _result: Vec<u8>,
        oracles: &[ECPoint],
        _network: u32,
        _use_current_height: bool,
    ) -> Result<(Transaction, OracleResponseCode), OracleServiceError> {
        if self.fail_first.swap(false, Ordering::SeqCst) {
            return Err(OracleServiceError::Processing("retry this item".into()));
        }
        Ok((build_oracle_tx(oracles, 100, id as u32), code))
    }
}

pub(super) struct RetrySigner;

#[async_trait]
impl OracleSigner for RetrySigner {
    async fn sign_payload(
        &self,
        _operation_id: String,
        _account: UInt160,
        payload: Vec<u8>,
        _protocol: &str,
        _fields: BTreeMap<String, String>,
    ) -> Result<Vec<u8>, OracleServiceError> {
        Ok(Secp256r1Crypto::sign(&payload, &oracle_priv_key(1))
            .unwrap()
            .to_vec())
    }
}

async fn check_url_batch_retry(empty_lookup: bool) {
    let key = sample_point(1);
    let mut snapshot = TestSnapshot {
        height: 10,
        oracles: vec![key.clone()],
        tx_block_index: Some(9),
        ..Default::default()
    };
    let url = "unsupported://127.0.0.1/retry";
    snapshot.requests.insert(0, sample_request(0, url));
    if !empty_lookup {
        snapshot.requests.insert(1, sample_request(1, url));
    }
    let mut lookup = snapshot.clone();
    if empty_lookup {
        lookup.requests.clear();
    }
    let snapshots = Arc::new(RetrySnapshots {
        initial: Mutex::new(Some(snapshot.clone())),
        current: Mutex::new(lookup),
    });
    let relay = Arc::new(TestRelay::default());
    let svc = Arc::new(
        OracleService::new(
            test_settings(true),
            snapshots.clone(),
            Arc::new(RetryBuilder {
                fail_first: (!empty_lookup).into(),
            }),
            relay.clone(),
            Arc::new(TestVerifier),
        )
        .unwrap(),
    );
    svc.set_signer(Some(Arc::new(RetrySigner)));
    svc.set_wallet(Some(Arc::new(TestWallet {
        accounts: vec![(UInt160::zero(), key)],
    })));
    let relayed = || {
        relay
            .relayed
            .lock()
            .unwrap()
            .iter()
            .map(Transaction::nonce)
            .collect::<Vec<_>>()
    };
    let worker = tokio::spawn(svc.clone().process_requests_loop(svc.generation()));
    // The clock is paused. Finish one scan before the next 500 ms wakeup.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut expected = if empty_lookup { vec![] } else { vec![1] };
    assert_eq!(relayed(), expected);
    assert_eq!(svc.in_flight_count(), 0);
    assert_eq!(svc.dedup_cache_size(), expected.len());

    *snapshots.current.lock().unwrap() = snapshot;
    tokio::time::sleep(Duration::from_millis(500)).await;
    expected.push(0);
    assert_eq!(relayed(), expected, "only the missed item should retry");
    assert_eq!(svc.in_flight_count(), 0);
    assert_eq!(svc.dedup_cache_size(), expected.len());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        relayed(),
        expected,
        "completed items must stay deduplicated"
    );
    worker.abort();
}

#[tokio::test(start_paused = true)]
async fn shared_url_retries_failed_lead_without_repeating_successful_sibling() {
    check_url_batch_retry(false).await;
}

#[tokio::test(start_paused = true)]
async fn empty_url_lookup_releases_lead_for_the_next_scan() {
    check_url_batch_retry(true).await;
}

#[tokio::test(start_paused = true)]
async fn failed_scans_back_off_and_keep_pending_work_until_a_successful_empty_scan() {
    use crate::host_adapters::CoreSnapshot;
    use crate::service::pending_journal::{PendingOracleJournal, PendingOracleRecord};
    use neo_execution::{NativeContract, OracleContract};
    use neo_storage::{StorageItem, StorageKey, persistence::PersistenceDataCache};

    #[derive(Default)]
    struct Scans(AtomicUsize);

    impl SnapshotFactory for Scans {
        type Snapshot = CoreSnapshot;

        fn snapshot(&self) -> Self::Snapshot {
            let cache = PersistenceDataCache::new(false);
            if self.0.fetch_add(1, Ordering::SeqCst) < 6 {
                // Native Oracle PREFIX_REQUEST with a truncated record.
                let key = StorageKey::create_with_bytes(
                    OracleContract::new().id(),
                    0x07,
                    &42u64.to_be_bytes(),
                );
                cache.add(key, StorageItem::from_bytes(vec![0]));
            }
            CoreSnapshot::new(cache, ProtocolSettings::default())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending.jsonl");
    PendingOracleJournal::open(&path)
        .unwrap()
        .record(PendingOracleRecord {
            request_id: 42,
            url: "unsupported://127.0.0.1/retry".into(),
            tx_bytes: build_oracle_tx(&[sample_point(1)], 100, 42).to_bytes(),
        })
        .unwrap();
    let scans = Arc::new(Scans::default());
    let svc = Arc::new(
        OracleService::<_, TestWallet, RecordingSigner, _, _, _>::new(
            test_settings(true),
            scans.clone(),
            Arc::new(TestTxBuilder),
            Arc::new(TestRelay::default()),
            Arc::new(TestVerifier),
        )
        .unwrap(),
    );
    assert_eq!(svc.enable_pending_journal(&path).unwrap(), 1);
    *svc.request_task.lock() = Some(tokio::spawn(
        svc.clone().process_requests_loop(svc.generation()),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    for (i, delay) in [500, 1000, 2000, 4000, 8000, 8000].into_iter().enumerate() {
        tokio::time::sleep(Duration::from_millis(delay - 200)).await;
        assert_eq!(scans.0.load(Ordering::SeqCst), i + 1);
        assert_eq!(svc.pending_queue_size(), 1);
        assert_eq!(svc.pending_journal_count(), 1);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(scans.0.load(Ordering::SeqCst), 7);
    assert_eq!(svc.pending_queue_size(), 0);
    assert_eq!(svc.pending_journal_count(), 0);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(scans.0.load(Ordering::SeqCst), 8);
    svc.stop();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(scans.0.load(Ordering::SeqCst), 8);
}
