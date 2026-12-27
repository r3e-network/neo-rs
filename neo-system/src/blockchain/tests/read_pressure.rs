use super::*;
use crate::mempool::tx_firewall::WitnessPhase;
use neo_storage::error::{StorageError, StorageResult};
use neo_storage::persistence::{
    ReadOnlyStore, ReadOnlyStoreGeneric, SeekDirection, Store, StoreSnapshot, WriteStore,
    providers::memory_store::MemoryStore, store::OnNewSnapshotDelegate,
    store_provider::StoreProvider,
};
use std::sync::atomic::AtomicUsize;
use tokio::sync::{mpsc, oneshot};

/// Fail only the fallible reader. An accidental live-view or infallible
/// snapshot fallback would still succeed, making the pressure cases fail.
#[derive(Clone)]
struct ReaderGate {
    inner: MemoryStore,
    busy: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    delay: Arc<std::sync::Mutex<Option<SlowRead>>>,
}

// Park one background read on a clean snapshot. This deliberately leaves
// the submitting thread and unrelated readers free to service more work.
struct SlowRead {
    caller: std::thread::ThreadId,
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

struct SlowSnapshot {
    inner: Arc<dyn StoreSnapshot>,
    gate: std::sync::Mutex<Option<SlowRead>>,
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for SlowSnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        let gate = self
            .gate
            .lock()
            .unwrap()
            .take_if(|read| read.caller != std::thread::current().id());
        if let Some(read) = gate {
            let _ = read.entered.send(());
            let _ = read
                .release
                .recv_timeout(std::time::Duration::from_secs(20));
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

impl WriteStore<Vec<u8>, Vec<u8>> for SlowSnapshot {
    fn delete(&mut self, _: Vec<u8>) -> StorageResult<()> {
        unreachable!("read-only snapshot")
    }

    fn put(&mut self, _: Vec<u8>, _: Vec<u8>) -> StorageResult<()> {
        unreachable!("read-only snapshot")
    }
}

impl StoreSnapshot for SlowSnapshot {
    fn pinned_rpc_view(&self) -> Option<(usize, u64)> {
        self.inner.pinned_rpc_view()
    }

    fn store(&self) -> Arc<dyn Store> {
        self.inner.store()
    }

    fn try_commit(&mut self) -> StorageResult<()> {
        unreachable!("read-only snapshot")
    }
}

impl StoreProvider for ReaderGate {
    fn name(&self) -> &str {
        "ReaderGate"
    }

    fn get_store(&self, _: &str) -> StorageResult<Arc<dyn Store>> {
        Ok(Arc::new(self.clone()))
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for ReaderGate {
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

impl ReadOnlyStore for ReaderGate {}

impl WriteStore<Vec<u8>, Vec<u8>> for ReaderGate {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.inner.delete(key)
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.inner.put(key, value)
    }
}

impl Store for ReaderGate {
    fn try_snapshot(&self) -> StorageResult<Arc<dyn StoreSnapshot>> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if self.busy.load(Ordering::Relaxed) {
            return Err(StorageError::backend("test readers exhausted"));
        }
        let inner = self.snapshot();
        if let Some(gate) = self.delay.lock().unwrap().take() {
            return Ok(Arc::new(SlowSnapshot {
                inner,
                gate: std::sync::Mutex::new(Some(gate)),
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

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn is_in_memory(&self) -> bool {
        true
    }
}

fn fixture() -> (Arc<NeoSystem>, Blockchain, ReaderGate, [Transaction; 2]) {
    let gate = ReaderGate {
        inner: MemoryStore::new(),
        busy: Arc::default(),
        requests: Arc::default(),
        delay: Arc::default(),
    };
    let settings = ProtocolSettings::default();
    let system = NeoSystem::new(settings.clone(), Some(Arc::new(gate.clone())), None).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut cache = system.store_cache();
    seed_gas_balance(&mut cache, key.get_script_hash(), 50_0000_0000);
    seed_gas_total_supply(&mut cache, settings.initial_gas_distribution);
    let mut actor = Blockchain::new(system.ledger_context());
    actor.system_context = Some(system.context());
    let txs = [20, 21].map(|end| build_signed_transaction_with_attrs(&settings, &key, end, vec![]));
    (system, actor, gate, txs)
}

#[tokio::test(start_paused = true)]
async fn a_stalled_store_read_releases_admission_and_only_its_exact_witness_is_isolated() {
    use std::time::{Duration, Instant};
    let (system, actor, gate, [payment, _]) = fixture();
    let witness = Witness::new_with_scripts(vec![], vec![OpCode::PUSH1.byte()]);
    let mut slow = Transaction::new();
    slow.set_signers(vec![Signer::new(witness.script_hash(), WitnessScope::NONE)]);
    slow.set_witnesses(vec![witness]);
    slow.set_network_fee(100_000_000);
    slow.set_valid_until_block(42);
    slow.set_script(vec![OpCode::PUSH1.byte()]);
    seed_gas_balance(
        &mut system.store_cache(),
        slow.sender().unwrap(),
        50_0000_0000,
    );

    // Let NeoSystem's actual blockchain task arm the maintenance interval.
    tokio::task::yield_now().await;
    let start = Instant::now();
    let (release, verdict) = loop {
        let (entered, parked) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        *gate.delay.lock().unwrap() = Some(SlowRead {
            caller: std::thread::current().id(),
            entered,
            release: wait,
        });
        let verdict = actor.on_new_transaction(&slow);
        assert!(start.elapsed() < Duration::from_secs(2));
        match parked.recv_timeout(Duration::from_secs(1)) {
            Ok(()) => break (release, verdict),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // No read happened. A worker that missed the whole deadline
                // must return capacity pressure without recording a strike.
                assert_eq!(verdict, VerifyResult::UnableToVerify);
                assert_eq!(system.context().witness_timeouts_total(), 0);
                assert_eq!(
                    system
                        .tx_firewall()
                        .witness_ban_count(neo_primitives::time_provider::unix_millis()),
                    0
                );
                std::thread::yield_now();
            }
            Err(error) => panic!("no answer from the scheduled reader: {error}"),
        }
    };
    // A descheduled worker may enter the read late. Its initial deferral
    // is not a strike. Either way this job really started and stays parked.
    let mut counted = match verdict {
        VerifyResult::LocalFailure => 1,
        VerifyResult::UnableToVerify => 0,
        other => panic!("unexpected stalled read result: {other:?}"),
    };
    assert_eq!(system.context().witness_timeouts_total(), counted);
    let firewall = system.tx_firewall();
    let now_ms = neo_primitives::time_provider::unix_millis();
    assert_eq!(firewall.witness_ban_count(now_ms), 0);
    assert_eq!(
        actor.on_new_transaction(&slow),
        VerifyResult::UnableToVerify
    );
    assert_eq!(actor.on_new_transaction(&payment), VerifyResult::Succeed);
    let mut other = slow.clone();
    other.set_nonce(slow.nonce().wrapping_add(1));
    // Unlike the standard payment above this also needs a worker. Check
    // the same bounded retry a caller gets under CPU scheduling pressure.
    let until = Instant::now() + Duration::from_secs(2);
    let mut retried_timeout = false;
    loop {
        assert!(Instant::now() < until);
        match actor.on_new_transaction(&other) {
            VerifyResult::Succeed => break,
            VerifyResult::UnableToVerify => std::thread::yield_now(),
            VerifyResult::LocalFailure if !retried_timeout => {
                retried_timeout = true;
                counted += 1;
                assert_eq!(system.context().witness_timeouts_total(), counted);
                assert!(
                    firewall
                        .check_transaction(&other, neo_primitives::time_provider::unix_millis())
                        .is_none()
                );
            }
            result => panic!("unexpected independent read result {result:?}"),
        }
    }
    assert_eq!(system.mempool().lock().verified_count(), 2);
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::task::yield_now().await;
    let now_ms = neo_primitives::time_provider::unix_millis();
    assert_eq!(firewall.witness_ban_count(now_ms), 1);
    assert_eq!(
        actor.on_new_transaction(&slow),
        VerifyResult::UnableToVerify
    );
    let ban = firewall.witness_bans(now_ms).pop().unwrap();
    assert_eq!(ban.tx_hash, slow.hash());
    assert_eq!(ban.hits, 1);
    assert_eq!(system.context().witness_timeouts_total(), counted);
    release.send(()).unwrap();
    // The late result cannot admit a transaction. Following a deliberate
    // release, only a fresh verification may insert it.
    assert!(firewall.release_witness_ban(&slow.hash(), ban.id, now_ms));
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        assert!(!system.mempool().lock().contains_key(&slow.hash()));
        match actor.on_new_transaction(&slow) {
            VerifyResult::Succeed => break,
            VerifyResult::UnableToVerify if Instant::now() < end => std::thread::yield_now(),
            result => panic!("unexpected fresh verification result {result:?}"),
        }
    }
    assert_eq!(system.mempool().lock().verified_count(), 3);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn reader_pressure_defers_admission_and_fill_without_mutating_the_pool() {
    let (system, actor, gate, [old, new]) = fixture();
    let context = system.context();
    let pool = system.mempool();
    let expected = context
        .try_read_snapshot_cache()
        .unwrap()
        .data_cache()
        .immutable_backing_view()
        .unwrap();
    pool.lock().new_transaction = Some(Box::new(move |_, event| {
        assert_eq!(event.snapshot.immutable_backing_view(), Some(expected));
        assert!(event.snapshot.detached_pinned_read().is_some());
    }));
    assert_eq!(actor.on_new_transaction(&old), VerifyResult::Succeed);
    let revision = pool.lock().verified_revision();
    let failures = context.admission_failures_total();
    gate.busy.store(true, Ordering::Relaxed);
    assert_eq!(actor.on_new_transaction(&new), VerifyResult::UnableToVerify);
    assert_eq!(
        actor.on_preverified_transaction(&new),
        VerifyResult::UnableToVerify
    );
    assert_eq!(context.admission_failures_total(), failures + 2);
    assert_eq!(context.witness_timeouts_total(), 0);

    let (sender, mut pending) = mpsc::channel(2);
    let fill = || {
        let (reply, mut receiver) = oneshot::channel();
        actor.handle_fill_memory_pool(
            FillMemoryPool {
                transactions: vec![old.clone(), new.clone()],
                reply: Some(reply),
            },
            &sender,
        );
        receiver.try_recv()
    };
    assert!(matches!(fill(), Err(oneshot::error::TryRecvError::Closed)));
    assert_eq!(pool.lock().verified_revision(), revision);
    assert_eq!(pool.lock().verified_hashes(), [old.hash()]);
    assert_eq!(pool.lock().unverified_count(), 0);
    assert!(pending.try_recv().is_err());

    gate.busy.store(false, Ordering::Relaxed);
    gate.requests.store(0, Ordering::Relaxed);
    fill().unwrap();
    assert_eq!(gate.requests.load(Ordering::Relaxed), 1);
    assert_eq!(pool.lock().verified_count(), 2);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn fill_only_restores_an_eligible_previous_witness_as_unverified() {
    let (system, actor, _, [same, original]) = fixture();
    let pool = system.mempool();
    for tx in [&same, &original] {
        assert_eq!(actor.on_new_transaction(tx), VerifyResult::Succeed);
    }
    let epoch = pool.lock().witness_tickets().current_epoch();
    let mut alternate = original.clone();
    alternate.set_witnesses(vec![Witness::empty()]);
    assert_eq!(alternate.hash(), original.hash());
    let now = neo_primitives::time_provider::unix_millis();
    for banned in [&same, &alternate] {
        system
            .tx_firewall()
            .record_witness_timeout(banned, WitnessPhase::Admission, now)
            .unwrap();
    }
    let (sender, mut pending) = mpsc::channel(2);
    let (reply, mut receiver) = oneshot::channel();
    actor.handle_fill_memory_pool(
        FillMemoryPool {
            transactions: vec![same.clone(), alternate],
            reply: Some(reply),
        },
        &sender,
    );
    // A complete fill signals that each input was attempted, not admitted.
    receiver.try_recv().unwrap();
    assert!(!pool.lock().contains_key(&same.hash()));
    let (saved, verified) = pool.lock().try_get_with_verified(&original.hash()).unwrap();
    assert!(!verified);
    assert_eq!(saved.witnesses(), original.witnesses());
    assert!(pool.lock().witness_tickets().current_epoch() > epoch);
    assert_eq!(system.tx_firewall().witness_ban_metrics(now).1.hits, 2);
    assert!(pending.try_recv().is_err());
    actor.handle_idle(&sender);
    assert_eq!(pool.lock().verified_hashes(), [original.hash()]);
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn persisted_blocks_under_reader_pressure_prune_and_defer_until_idle() {
    for count in [1, 2] {
        let (system, actor, gate, [confirmed, survivor]) = fixture();
        let pool = system.mempool();
        for tx in [&confirmed, &survivor] {
            assert_eq!(actor.on_new_transaction(tx), VerifyResult::Succeed);
        }
        let mut previous = system.genesis_block();
        let mut blocks = Vec::new();
        for index in 1..=count {
            let mut block = PayloadBlock::new();
            block.header.set_index(index);
            block.header.set_prev_hash(previous.hash());
            block.header.set_timestamp(previous.header.timestamp() + 1);
            if index == 1 {
                block.transactions.push(confirmed.clone());
                block.rebuild_merkle_root();
            }
            system.persist_block(block.clone()).unwrap();
            previous = Arc::new(block);
            blocks.push(Arc::clone(&previous));
        }
        gate.busy.store(true, Ordering::Relaxed);
        gate.requests.store(0, Ordering::Relaxed);
        if count == 1 {
            actor
                .handle_persist_completed(PersistCompleted { block: previous })
                .await;
        } else {
            actor.handle_persist_completed_batch(&blocks).await;
        }
        assert_eq!(gate.requests.load(Ordering::Relaxed), 1);
        assert!(!pool.lock().contains_key(&confirmed.hash()));
        assert_eq!(pool.lock().unverified_hashes(), [survivor.hash()]);
        let (sender, mut pending) = mpsc::channel(2);
        actor.handle_idle(&sender);
        assert_eq!(pool.lock().unverified_hashes(), [survivor.hash()]);
        assert!(pending.try_recv().is_err());
        gate.busy.store(false, Ordering::Relaxed);
        actor.handle_idle(&sender);
        assert_eq!(pool.lock().verified_hashes(), [survivor.hash()]);
        system.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn header_backlog_skips_readers_except_for_genesis_persist() {
    let (system, actor, gate, [tx, _]) = fixture();
    let pool = system.mempool();
    assert_eq!(actor.on_new_transaction(&tx), VerifyResult::Succeed);
    let mut header = Header::new();
    header.set_index(2);
    system.context().header_cache().reset_to_tip(Some(header));
    gate.requests.store(0, Ordering::Relaxed);
    actor
        .handle_persist_completed(PersistCompleted {
            block: system.genesis_block(),
        })
        .await;
    assert_eq!(gate.requests.load(Ordering::Relaxed), 1);
    assert_eq!(pool.lock().verified_hashes(), [tx.hash()]);
    let mut first = PayloadBlock::new();
    first.header.set_index(1);
    actor
        .handle_persist_completed_batch(&[Arc::new(first)])
        .await;
    actor.handle_idle(&mpsc::channel(1).0);
    assert_eq!(gate.requests.load(Ordering::Relaxed), 1);
    assert_eq!(pool.lock().unverified_hashes(), [tx.hash()]);
    system.shutdown().await.unwrap();
}
