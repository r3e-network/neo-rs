//! Chain changes during Oracle requests, without HTTP or a live signer.
use super::part_1::{RetryBuilder, RetrySigner, RetrySnapshots};
use super::*;
use neo_wallets::KeyPair;
use tokio::sync::Notify;

fn snapshot(other: u8) -> TestSnapshot {
    TestSnapshot {
        height: 10,
        oracles: vec![sample_point(1), sample_point(other)],
        requests: BTreeMap::from([(7, sample_request(7, "unsupported://127.0.0.1/rotate"))]),
        tx_block_index: Some(9),
        ..Default::default()
    }
}

fn wallet() -> Arc<TestWallet> {
    Arc::new(TestWallet {
        accounts: vec![(UInt160::zero(), sample_point(1))],
    })
}

#[tokio::test(start_paused = true)]
async fn oracle_tip_rebuilds_only_after_committing_a_changed_assignment() {
    let initial = snapshot(2);
    let snapshots = Arc::new(RetrySnapshots {
        initial: Mutex::new(None),
        current: Mutex::new(initial.clone()),
    });
    let relay = Arc::new(TestRelay::default());
    let mut settings = test_settings(true);
    settings.auto_start = true;
    let svc = Arc::new(
        OracleService::new(
            settings,
            snapshots.clone(),
            Arc::new(RetryBuilder {
                fail_first: false.into(),
            }),
            relay.clone(),
            Arc::new(TestVerifier),
        )
        .unwrap(),
    );
    svc.set_self_ref();
    svc.set_signer(Some(Arc::new(RetrySigner)));
    svc.handle_wallet_changed(Some(wallet()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let queued = || {
        let queue = svc.pending_queue.lock();
        let task = &queue[&7];
        assert_eq!(task.signs.len(), 1);
        task.tx.clone().unwrap()
    };
    let old = queued();
    assert_eq!(svc.dedup_cache_size(), 1);

    // Reopening the same wallet drops partial work. Do not wait for
    // the five-minute deduplication TTL to sign the same request again.
    svc.handle_wallet_changed(Some(wallet()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(queued().hash(), old.hash());
    let next = snapshot(3);
    svc.handle_committing_with_snapshot(TEST_NETWORK, &next);
    svc.handle_committed(TEST_NETWORK); // Store still shows the old assignment.
    assert_eq!(queued().hash(), old.hash());

    *snapshots.current.lock().unwrap() = next.clone();
    svc.handle_committed(TEST_NETWORK);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let rebuilt = queued();
    assert_ne!(
        rebuilt.hash(),
        old.hash(),
        "A remains designated but B was replaced by C"
    );
    assert_eq!(
        rebuilt.hash(),
        build_oracle_tx(&next.oracles, 100, 7).hash()
    );
    let peer = KeyPair::from_private_key(&oracle_priv_key(3)).unwrap();
    let key = peer.get_public_key_point().unwrap();
    let sign = peer
        .sign(&neo_protocol::get_sign_data_vec(&rebuilt, TEST_NETWORK).unwrap())
        .unwrap();
    let mut message = key.as_bytes().to_vec();
    message.extend_from_slice(&7u64.to_le_bytes());
    message.extend_from_slice(&sign);
    svc.submit_oracle_response(key, 7, sign, peer.sign(&message).unwrap())
        .unwrap();
    assert_eq!(relay.relayed.lock().unwrap().len(), 1);
    assert!(svc.is_request_finished(7));

    // Queued for admission is not the same as committed. A rotation
    // invalidates even the finished marker if this ID is still on chain.
    *snapshots.current.lock().unwrap() = initial;
    svc.handle_committed(TEST_NETWORK);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!svc.is_request_finished(7));
    assert_eq!(queued().hash(), old.hash());
    assert_eq!(relay.relayed.lock().unwrap().len(), 1);
    svc.stop();
}

#[tokio::test]
async fn oracle_tip_reconciles_a_manual_worker_only_while_running() {
    let mut initial = snapshot(2);
    initial.requests.clear();
    let snapshots = Arc::new(RetrySnapshots {
        initial: Mutex::new(None),
        current: Mutex::new(initial.clone()),
    });
    let svc = Arc::new(
        OracleService::new(
            test_settings(true),
            snapshots.clone(),
            Arc::new(TestTxBuilder),
            Arc::new(TestRelay::default()),
            Arc::new(TestVerifier),
        )
        .unwrap(),
    );
    svc.set_signer(Some(RecordingSigner::new(Vec::new())));
    svc.handle_wallet_changed(Some(wallet()));
    svc.handle_committed(TEST_NETWORK);
    assert!(!svc.is_running());
    svc.start(wallet());
    assert!(svc.ready_for(&initial.oracles));

    let next = vec![sample_point(1), sample_point(3)];
    snapshots.current.lock().unwrap().oracles = next.clone();
    svc.handle_committed(TEST_NETWORK);
    assert!(svc.ready_for(&next));
    snapshots.current.lock().unwrap().oracles = initial.oracles.clone();
    svc.handle_committing(TEST_NETWORK); // Integrations with only the store hook.
    assert!(svc.ready_for(&initial.oracles));

    svc.stop();
    svc.handle_committed(TEST_NETWORK);
    assert!(!svc.is_running());
}

#[derive(Default)]
struct PausedSigner {
    started: Notify,
    resume: Notify,
    calls: AtomicUsize,
    pause_at: usize,
}

#[async_trait]
impl OracleSigner for PausedSigner {
    async fn sign_payload(
        &self,
        _id: String,
        _account: UInt160,
        payload: Vec<u8>,
        _protocol: &str,
        _fields: BTreeMap<String, String>,
    ) -> Result<Vec<u8>, OracleServiceError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == self.pause_at {
            self.started.notify_one();
            self.resume.notified().await;
        }
        Ok(KeyPair::from_private_key(&oracle_priv_key(1))
            .unwrap()
            .sign(&payload)
            .unwrap())
    }
}

#[tokio::test(start_paused = true)]
async fn oracle_tip_discards_a_signature_returned_after_stop() {
    for restart in [false, true] {
        let snapshot = snapshot(2);
        let request = snapshot.requests[&7].clone();
        let relay = Arc::new(TestRelay::default());
        let signer = Arc::new(PausedSigner::default());
        let svc = Arc::new(
            OracleService::new(
                test_settings(true),
                Arc::new(TestSnapshots { snapshot }),
                Arc::new(RetryBuilder {
                    fail_first: false.into(),
                }),
                relay.clone(),
                Arc::new(TestVerifier),
            )
            .unwrap(),
        );
        svc.set_wallet(Some(wallet()));
        svc.set_signer(Some(signer.clone()));
        let work = svc.clone();
        let pending =
            tokio::spawn(async move { work.process_request(work.generation(), 7, request).await });
        tokio::time::timeout(Duration::from_secs(3), signer.started.notified())
            .await
            .unwrap();
        svc.stop();
        if restart {
            svc.start(wallet());
        }
        signer.resume.notify_one();
        let completed = pending.await.unwrap().unwrap();
        assert!(completed.is_empty());
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Exactly one interrupted call plus the replacement's own three.
        assert_eq!(
            signer.calls.load(Ordering::SeqCst),
            if restart { 4 } else { 1 }
        );
        assert_eq!(svc.pending_queue_size(), usize::from(restart));
        assert!(relay.relayed.lock().unwrap().is_empty());
        svc.stop();
    }
}

#[tokio::test(start_paused = true)]
async fn oracle_tip_does_not_suppress_retry_after_a_paused_submission() {
    let current = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let tip = current.clone();
    let signer = Arc::new(PausedSigner {
        pause_at: 2, // Main and backup were signed, peer submission is pending.
        ..Default::default()
    });
    let snapshot = snapshot(2);
    let nodes = snapshot.oracles.clone();
    let svc = Arc::new(
        OracleService::new(
            test_settings(true),
            Arc::new(TestSnapshots { snapshot }),
            Arc::new(RetryBuilder {
                fail_first: false.into(),
            }),
            Arc::new(TestRelay::default()),
            Arc::new(TestVerifier),
        )
        .unwrap()
        .with_signing_tip(move |_| tip.load(Ordering::SeqCst)),
    );
    svc.set_signer(Some(signer.clone()));
    svc.start(wallet());
    tokio::time::timeout(Duration::from_secs(3), signer.started.notified())
        .await
        .unwrap();
    assert!(svc.ready_for(&nodes));
    current.store(false, Ordering::SeqCst);
    signer.resume.notify_one();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!svc.ready_for(&nodes));
    assert!(svc.workers_running());
    assert_eq!(signer.calls.load(Ordering::SeqCst), 3);
    assert_eq!(svc.in_flight_count(), 0);
    assert_eq!(svc.dedup_cache_size(), 0);
    current.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(svc.ready_for(&nodes));
    assert_eq!(svc.dedup_cache_size(), 1, "the pending ID must be retried");
    assert_eq!(signer.calls.load(Ordering::SeqCst), 6);
    svc.stop();
}
