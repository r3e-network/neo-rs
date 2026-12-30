use super::*;
use neo_execution::ledger::validation::transaction_witness::outstanding_witness_check;
use neo_storage::error::StorageResult;
use neo_storage::persistence::{
    ReadOnlyStore, ReadOnlyStoreGeneric, SeekDirection, Store, StoreSnapshot, WriteStore,
    providers::memory_store::MemoryStore, store::OnNewSnapshotDelegate,
    store_provider::StoreProvider,
};
use neo_wallets::KeyPair;
use std::sync::{Weak, mpsc};
use std::thread;

// Only a worker reading the primary's pinned view can take this gate. Live
// reads, write snapshots and the primary's own ledger checks never wait.
struct Pause {
    caller: thread::ThreadId,
    entered: mpsc::Sender<(usize, u64)>,
    release: mpsc::Receiver<()>,
}

#[derive(Clone)]
struct TestStore {
    inner: MemoryStore,
    pause: Arc<Mutex<Option<Pause>>>,
}

struct TestView {
    inner: Arc<dyn StoreSnapshot>,
    pause: Arc<Mutex<Option<Pause>>>,
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for TestView {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        let pause = self
            .pause
            .lock()
            .take_if(|p| p.caller != thread::current().id());
        if let Some(pause) = pause {
            let _ = pause.entered.send(self.inner.pinned_rpc_view().unwrap());
            let _ = pause.release.recv_timeout(Duration::from_secs(5));
        }
        self.inner.try_get(key)
    }

    fn find(
        &self,
        prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        self.inner.find(prefix, direction)
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for TestView {
    fn put(&mut self, _: Vec<u8>, _: Vec<u8>) -> StorageResult<()> {
        unreachable!("read-only proposal snapshot")
    }
    fn delete(&mut self, _: Vec<u8>) -> StorageResult<()> {
        unreachable!("read-only proposal snapshot")
    }
}

impl StoreSnapshot for TestView {
    fn pinned_rpc_view(&self) -> Option<(usize, u64)> {
        self.inner.pinned_rpc_view()
    }
    fn store(&self) -> Arc<dyn Store> {
        self.inner.store()
    }
    fn try_commit(&mut self) -> StorageResult<()> {
        unreachable!("read-only proposal snapshot")
    }
}

impl StoreProvider for TestStore {
    fn name(&self) -> &str {
        "ProposalReadDelay"
    }
    fn get_store(&self, _: &str) -> StorageResult<Arc<dyn Store>> {
        Ok(Arc::new(self.clone()))
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for TestStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        self.inner.try_get(key)
    }
    fn find(
        &self,
        prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.inner.find(prefix, direction)
    }
}

impl ReadOnlyStore for TestStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for TestStore {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.inner.put(key, value)
    }
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.inner.delete(key)
    }
}

impl Store for TestStore {
    fn try_snapshot(&self) -> StorageResult<Arc<dyn StoreSnapshot>> {
        let inner = self.inner.try_snapshot()?;
        if self
            .pause
            .lock()
            .as_ref()
            .is_some_and(|p| p.caller == thread::current().id())
        {
            return Ok(Arc::new(TestView {
                inner,
                pause: self.pause.clone(),
            }));
        }
        Ok(inner)
    }
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        self.inner.snapshot()
    }
    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
        self.inner.on_new_snapshot(handler);
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn is_in_memory(&self) -> bool {
        true
    }
}

fn candidates(system: &NeoSystem) -> [Transaction; 3] {
    // Two valid invocations of the same custom witness. The application
    // and the verification script both just return true.
    let variant = |value: OpCode| {
        Witness::new_with_scripts(
            vec![value.byte()],
            vec![OpCode::DROP.byte(), OpCode::PUSH1.byte()],
        )
    };
    let witness = variant(OpCode::PUSH0);
    let mut slow = Transaction::new();
    slow.set_script(vec![OpCode::PUSH1.byte()]);
    slow.set_valid_until_block(42);
    slow.set_network_fee(100_000_000);
    slow.set_system_fee(1);
    slow.set_signers(vec![Signer::new(witness.script_hash(), WitnessScope::NONE)]);
    slow.set_witnesses(vec![witness]);
    let mut replacement = slow.clone();
    replacement.set_witnesses(vec![variant(OpCode::PUSH1)]);
    assert_eq!(slow.hash(), replacement.hash());
    assert_ne!(slow.witnesses(), replacement.witnesses());

    // A lower-priority ordinary single-signature transaction needs no
    // custom-witness worker, even if all the other slots are busy.
    let key = KeyPair::generate().unwrap();
    let mut payment = slow.clone();
    payment.set_signers(vec![Signer::new(key.get_script_hash(), WitnessScope::NONE)]);
    payment.set_network_fee(30_000_000);
    let data = neo_protocol::get_sign_data_vec(&payment, system.settings().network).unwrap();
    let mut invocation = ScriptBuilder::new();
    invocation.emit_push(&key.sign(&data).unwrap());
    payment.set_witnesses(vec![Witness::new_with_scripts(
        invocation.to_array(),
        key.get_verification_script(),
    )]);

    let mut store = system.context().store_snapshot_cache();
    let balance = AccountState::with_balance(500_000_000i64.into());
    let bytes = BinarySerializer::serialize_stack_value(
        &balance.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .unwrap();
    for sender in [slow.sender().unwrap(), payment.sender().unwrap()] {
        let account =
            StorageKey::create_with_uint160(GasToken::new().id(), PREFIX_ACCOUNT, &sender);
        store
            .try_update(account, StorageItem::from_bytes(bytes.clone()))
            .unwrap();
    }
    store.try_commit().unwrap();
    [slow, payment, replacement]
}

fn wait_until_finished(worker: Weak<()>) {
    let until = Instant::now() + Duration::from_secs(2);
    while worker.strong_count() != 0 {
        assert!(Instant::now() < until, "released read did not finish");
        thread::yield_now();
    }
}

#[tokio::test]
async fn late_witness_read_isolates_only_its_variant_and_keeps_the_next_proposal_candidate() {
    let pause = Arc::new(Mutex::new(None));
    let provider = TestStore {
        inner: MemoryStore::new(),
        pause: pause.clone(),
    };
    let settings = ProtocolSettings {
        network: TEST_NETWORK,
        seed_list: vec![],
        ..Default::default()
    };
    let system = NeoSystem::new(settings, Some(Arc::new(provider)), None).unwrap();
    let [slow, payment, replacement] = candidates(&system);
    let pool = system.mempool();
    let fw = system.tx_firewall();
    fw.set_auto_strike_enabled(true);
    let view = system.try_read_snapshot().unwrap();
    let snapshot = view.data_cache();
    let pin = snapshot.immutable_backing_view().unwrap();
    let admit = |tx: &Transaction| pool.lock().try_add(tx.clone(), snapshot, system.settings());
    // A cold worker may miss the dispatch window on a loaded host.
    // Warm-up has no delay gate yet. Only an inconclusive admission can
    // be retried, and only while both pool and isolation state are empty.
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        match admit(&slow) {
            VerifyResult::Succeed => break,
            VerifyResult::UnableToVerify if Instant::now() < until => {
                assert_eq!(pool.lock().count(), 0);
                assert_eq!(fw.witness_ban_count(ConsensusActor::current_time_ms()), 0);
                thread::yield_now();
            }
            other => panic!("unexpected initial admission: {other:?}"),
        }
    }
    assert_eq!(admit(&payment), VerifyResult::Succeed);
    assert!(
        pool.lock()
            .top_verified_hashes_match(&[slow.hash(), payment.hash()])
    );

    let mut attempts = 0;
    let (worker, release) = loop {
        attempts += 1;
        let (entered, parked) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        *pause.lock() = Some(Pause {
            caller: thread::current().id(),
            entered,
            release: wait,
        });
        let (actor, payload) = prepare_request(&system, &payment).await;
        assert_eq!(
            prepare_message(&payload).transaction_hashes,
            [payment.hash()]
        );
        assert_eq!(actor.proposal_transactions.len(), 1);
        let worker = outstanding_witness_check(&slow, snapshot);
        if !pool.lock().contains_key(&slow.hash()) {
            assert_eq!(parked.recv_timeout(Duration::from_secs(1)).unwrap(), pin);
            break (
                worker.expect("proposal returned before the read finished"),
                release,
            );
        }
        // A busy or late-starting worker defers the candidate without a
        // verdict. Only retry that case, and never accept it as a timeout.
        assert!(actor.candidate_template.is_none() && attempts < 4);
        assert_eq!(fw.witness_ban_count(ConsensusActor::current_time_ms()), 0);
        pause.lock().take();
        drop(release);
        if let Some(job) = worker {
            wait_until_finished(job);
        }
    };

    let now = ConsensusActor::current_time_ms();
    let bans = fw.witness_bans(now);
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0].stage, "proposal");
    assert_eq!(bans[0].tx_hash, slow.hash());
    assert!(!fw.is_tx_hash_blacklisted(&slow.hash(), now));
    assert_eq!(admit(&slow), VerifyResult::UnableToVerify);
    assert_eq!(admit(&replacement), VerifyResult::Succeed);
    let revision = pool.lock().verified_revision();
    release.send(()).unwrap();
    wait_until_finished(worker);
    assert_eq!(pool.lock().verified_revision(), revision);
    assert!(
        pool.lock()
            .top_verified_hashes_match(&[replacement.hash(), payment.hash()])
    );
    let (saved, verified) = pool.lock().try_get_with_verified(&slow.hash()).unwrap();
    assert!(verified);
    assert_eq!(saved.witnesses(), replacement.witnesses());
    assert_no_script_strike(&system, &slow);
    drop(view);
    system.shutdown().await.unwrap();
}

#[cfg(all(feature = "tee", not(feature = "tee-sgx")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tee_preserves_quarantine_after_a_shorter_public_hold_expires() {
    use crate::keystore::tee_integration::{PrivacyEncryption, TeeRuntime, TeeRuntimeEnv};
    use neo_system::mempool::{QuarantineConfig, QuarantineMetadata};

    let settings = ProtocolSettings {
        network: TEST_NETWORK,
        seed_list: vec![],
        ..Default::default()
    };
    let system = NeoSystem::new(settings, None, None).unwrap();
    let [public, payment, private] = candidates(&system);
    let hash = public.hash();
    let pool = system.mempool();
    let fw = system.tx_firewall();
    let dir = tempfile::tempdir().unwrap();
    let runtime = TeeRuntime::with_privacy_and_env(
        dir.path().to_path_buf(),
        "fcfs",
        8,
        PrivacyEncryption::TeeSealedKey,
        &TeeRuntimeEnv {
            backend: Some("software".into()),
            ..Default::default()
        },
    )
    .unwrap();
    runtime
        .mempool
        .add_transaction(
            hash.to_array(),
            private.to_bytes(),
            private.network_fee(),
            private.system_fee(),
            private.sender().unwrap().to_array(),
        )
        .unwrap();
    assert_eq!(runtime.mempool.resolve_pending().resolved, 1);

    // A short operator hold removes only the public entry. Expire it
    // without re-admission while the independent hash quarantine is live.
    {
        let store = system.store_cache();
        let mut guard = pool.lock();
        for tx in [public, payment.clone()] {
            assert_eq!(
                guard.try_add(tx, store.data_cache(), system.settings()),
                VerifyResult::Succeed
            );
        }
        let now = ConsensusActor::current_time_ms();
        let start = now - 6_000;
        guard
            .configure_quarantine(
                QuarantineConfig {
                    automatic_enabled: true,
                    ..Default::default()
                },
                start,
            )
            .unwrap();
        guard
            .quarantine_transaction(
                QuarantineMetadata {
                    transaction_hash: hash,
                    evidence_refs: vec!["test".into()],
                    context: "review".into(),
                    rule_version: "test".into(),
                    created_at_unix_ms: start,
                    expires_at_unix_ms: start + 30_000,
                    episode: 0,
                    cumulative_active_ms: 0,
                },
                start,
            )
            .unwrap();
        guard
            .hold_transaction(&hash, "review", 5_000, start)
            .unwrap();
        assert_eq!(fw.prune_expired(now), 1);
        assert!(!guard.contains_key(&hash));
        assert!(guard.is_quarantined(&hash, now));
        assert!(fw.check_transaction(&private, now).is_none());
    }

    let select = || {
        MempoolCandidateSource::tee_ordered_candidates(
            &runtime,
            &pool,
            fw,
            system.current_block_index(),
            2,
        )
    };
    let selected = select();
    assert_eq!(selected.len(), 1, "live quarantine covers both witnesses");
    assert_eq!(selected[0].0.hash(), payment.hash());
    assert_eq!(
        runtime.mempool.get_resolved_transaction(&hash.to_array()),
        Some(private.to_bytes())
    );
    assert!(pool.lock().release_quarantine(&hash));
    let released = select();
    assert_eq!(released.len(), 2);
    assert_eq!(released[0].0.to_bytes(), private.to_bytes());
    assert_eq!(released[1].0.hash(), payment.hash());
    runtime.shutdown().unwrap();
    system.shutdown().await.unwrap();
}
