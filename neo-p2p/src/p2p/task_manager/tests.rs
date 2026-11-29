use super::*;
use crate::p2p::payloads::{
    InventoryType, extensible_payload::ExtensiblePayload, header::Header, inv_payload::InvPayload,
    transaction::Transaction,
};
use async_trait::async_trait;
use neo_actors::{ActorPath, ActorRuntimeResult, EventStreamHandle};
use neo_ledger::{BlockchainHandle, HeaderCache, LedgerContext};
use neo_primitives::{UInt160, contains_transaction_type::ContainsTransactionType};
use std::sync::Weak;
use tokio::sync::mpsc;

fn insert_session(manager: &mut TaskManager, actor: &ActorRef) -> String {
    let path = actor.path().to_string();
    manager.sessions.insert(
        path.clone(),
        SessionEntry {
            actor: actor.clone(),
            session: TaskSession::new(&VersionPayload::default()),
        },
    );
    path
}

/// An otherwise default block identified by `index` and `nonce`.
pub(super) fn block_with_index_and_nonce(index: u32, nonce: u64) -> Block {
    let mut block = Block::new();
    block.header.set_index(index);
    block.header.set_nonce(nonce);
    block
}

pub(super) fn block_hash(block: &Block) -> UInt256 {
    let mut clone = block.clone();
    clone.try_hash().expect("block hash")
}

/// One request round for `path`; whether it sent a block request.
fn request_round(manager: &mut TaskManager, path: &str) -> bool {
    let before = manager.tick.requests;
    manager.with_session_mut(path, |entry, this| this.request_tasks_entry(entry));
    manager.tick.requests != before
}

/// Fills the pipelines of `paths` the way a live sync does: the peers get a
/// request round in turn, and the first block of every request arrives before
/// the next round, which releases the peer's next request.
fn fill_pipelines(manager: &mut TaskManager, paths: &[&str]) {
    loop {
        let mut sent = false;
        for path in paths {
            manager.with_session_mut(path, |entry, _| {
                if let Some((start, _)) = entry.session.pending_index_request() {
                    entry.session.note_block_arrived(start);
                }
            });
            sent |= request_round(manager, path);
        }
        if !sent {
            return;
        }
    }
}

fn fill_pipeline(manager: &mut TaskManager, path: &str) {
    fill_pipelines(manager, &[path]);
}

/// Minimal in-memory `P2PContext` for scheduling tests: empty store plus fresh
/// ledger/header state. A full `NeoSystem` cannot be used here: the dev-dep
/// cycle would compile two distinct `neo-p2p` instances, so the trait the
/// system implements would not be this crate's `P2PContext`.
struct TestContext {
    ledger: Arc<LedgerContext>,
    header_cache: Arc<HeaderCache>,
}

impl std::fmt::Debug for TestContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestContext").finish_non_exhaustive()
    }
}

impl TestContext {
    fn shared() -> Arc<dyn P2PContext> {
        Arc::new(Self {
            ledger: Arc::new(LedgerContext::default()),
            header_cache: Arc::new(HeaderCache::new()),
        })
    }
}

#[async_trait]
impl P2PContext for TestContext {
    fn highest_header_index(&self) -> u32 {
        self.ledger.highest_header_index()
    }

    fn header_tip_index(&self) -> Option<u32> {
        self.header_cache.last().map(|header| header.index())
    }

    fn contains_block(&self, _hash: &UInt256) -> bool {
        false
    }

    fn contains_ledger_transaction(&self, _hash: &UInt256) -> bool {
        false
    }

    fn event_stream(&self) -> EventStreamHandle {
        unimplemented!("not exercised by scheduling tests")
    }

    fn blockchain(&self) -> BlockchainHandle {
        unimplemented!("not exercised by scheduling tests")
    }

    fn task_manager(&self) -> TaskManagerHandle {
        unimplemented!("not exercised by scheduling tests")
    }

    fn mempool_capacity(&self) -> usize {
        0
    }

    fn is_fast_sync_mode(&self) -> bool {
        false
    }

    fn current_block_index(&self) -> u32 {
        self.ledger.current_height()
    }

    fn try_get_block(&self, _hash: &UInt256) -> Option<neo_ledger::Block> {
        None
    }

    fn try_get_extensible(&self, _hash: &UInt256) -> Option<ExtensiblePayload> {
        None
    }

    fn try_get_relay_extensible(&self, _hash: &UInt256) -> Option<ExtensiblePayload> {
        None
    }

    fn block_hashes_from(&self, _hash_start: &UInt256, _count: usize) -> Vec<UInt256> {
        Vec::new()
    }

    fn block_hash_at(&self, _index: u32) -> Option<UInt256> {
        None
    }

    fn headers_from_index(&self, _index_start: u32, _count: usize) -> Vec<Header> {
        Vec::new()
    }

    fn try_get_transaction_from_mempool(&self, _hash: &UInt256) -> Option<Transaction> {
        None
    }

    fn contains_transaction(&self, _hash: &UInt256) -> ContainsTransactionType {
        ContainsTransactionType::NotExist
    }

    fn contains_conflict_hash(&self, _hash: &UInt256, _signers: &[UInt160]) -> bool {
        false
    }

    fn is_recently_rejected(&self, _hash: &UInt256) -> bool {
        false
    }

    fn mempool_transaction_hashes(&self) -> Vec<UInt256> {
        Vec::new()
    }

    async fn enqueue_preverify(
        &self,
        _transaction: Transaction,
        _relay: bool,
        _sender: Option<ActorRef>,
    ) -> ActorRuntimeResult<()> {
        Ok(())
    }
}

#[test]
fn complete_inventory_records_non_header_hashes_only() {
    let mut manager = TaskManager::new();
    let (mailbox, _rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-known-hash"),
        mailbox,
        Weak::new(),
    );
    let block_hash = UInt256::from([9u8; 32]);

    manager.complete_inventory(&actor, HEADER_TASK_HASH, None, None);
    assert!(!manager.is_known_hash(&HEADER_TASK_HASH));

    manager.complete_inventory(&actor, block_hash, None, None);
    assert!(manager.is_known_hash(&block_hash));
}

#[test]
fn mempool_request_is_one_shot_and_marks_sent_before_delivery_result() {
    let mut session = TaskSession::new(&VersionPayload::default());
    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-mempool"),
        mailbox,
        Weak::new(),
    );

    assert!(request_mempool_once(&actor, &mut session));
    assert!(session.mempool_sent);
    assert!(rx.try_recv().is_ok());

    assert!(!request_mempool_once(&actor, &mut session));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn request_tasks_rolls_back_header_and_index_tasks_when_peer_send_fails() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, rx) = mpsc::channel(1);
    drop(rx);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-send-failure"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    {
        let session = &mut manager.sessions.get_mut(&path).expect("session").session;
        session.is_full_node = true;
        session.last_block_index = 5;
    }

    manager.with_session_mut(&path, |entry, this| {
        this.request_tasks_entry(entry);
    });

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(manager.global_inv_tasks.is_empty());
    assert!(session.inv_tasks.is_empty());
    assert!(manager.global_index_tasks.is_empty());
    assert!(session.index_tasks.is_empty());
}

#[test]
fn restart_tasks_from_non_owner_preserves_other_session_inventory_count() {
    let mut manager = TaskManager::new();
    let hash = UInt256::from([7u8; 32]);

    let (owner_mailbox, _owner_rx) = mpsc::channel(8);
    let owner = ActorRef::new(
        ActorPath::root("test", "peer-inv-owner"),
        owner_mailbox,
        Weak::new(),
    );
    let owner_path = insert_session(&mut manager, &owner);
    assert!(manager.increment_inv_task(hash));
    manager
        .sessions
        .get_mut(&owner_path)
        .expect("owner session")
        .session
        .register_inv_task(hash);

    let (reporter_mailbox, mut reporter_rx) = mpsc::channel(8);
    let reporter = ActorRef::new(
        ActorPath::root("test", "peer-inv-not-found"),
        reporter_mailbox,
        Weak::new(),
    );
    let reporter_path = insert_session(&mut manager, &reporter);

    // The reporting peer never owned the hash, so its NotFound must only add a
    // request for itself; the owner's global task count has to survive.
    manager.on_restart_tasks(&reporter, InvPayload::new(InventoryType::Block, vec![hash]));

    assert_eq!(manager.global_inv_tasks.count(&hash), 2);
    assert!(
        manager
            .sessions
            .get(&owner_path)
            .expect("owner session")
            .session
            .inv_tasks
            .contains_key(&hash)
    );
    let reporter_session = &manager
        .sessions
        .get(&reporter_path)
        .expect("reporter")
        .session;
    assert!(reporter_session.inv_tasks.contains_key(&hash));
    assert!(reporter_rx.try_recv().is_ok());

    // A retry from an owning session releases and re-acquires its own count.
    manager.on_restart_tasks(&reporter, InvPayload::new(InventoryType::Block, vec![hash]));
    assert_eq!(manager.global_inv_tasks.count(&hash), 2);
}

#[test]
fn complete_inventory_stores_hashable_block() {
    let mut manager = TaskManager::new();
    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-valid-block"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .register_index_task(7);
    let block = block_with_index_and_nonce(7, 1);
    let hash = block_hash(&block);

    manager.complete_inventory(&actor, hash, Some(block), Some(7));

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(session.received_block.contains_key(&7));
    assert!(
        manager.global_index_tasks.is_tracked(&7),
        "a received block keeps its height tracked until it is persisted"
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn complete_inventory_disconnects_conflicting_block() {
    let mut manager = TaskManager::new();
    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-conflict-block"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    let existing = block_with_index_and_nonce(7, 1);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .store_received_block(7, existing);
    let incoming = block_with_index_and_nonce(7, 2);
    let incoming_hash = block_hash(&incoming);

    manager.complete_inventory(&actor, incoming_hash, Some(incoming), Some(7));

    assert!(rx.try_recv().is_ok());
}

#[test]
fn persist_failed_releases_cached_height_for_retry() {
    let mut manager = TaskManager::new();
    let (mailbox, _rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-persist-retry"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    let block = block_with_index_and_nonce(9, 1);
    let session = &mut manager.sessions.get_mut(&path).expect("session").session;
    session.store_received_block(9, block);
    session.register_index_task(9);
    assert!(manager.increment_index_task(9));

    manager.on_persist_failed(9);

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(!session.received_block.contains_key(&9));
    assert!(!session.index_tasks.contains_key(&9));
    assert!(!manager.global_index_tasks.is_tracked(&9));
}

#[test]
fn stalled_frontier_is_released_and_directly_requested_after_persistence_timeout() {
    let mut manager = TaskManager::new();
    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-stalled-frontier"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now()
        .checked_sub(manager.task_timeout + Duration::from_secs(1))
        .unwrap();
    let session = &mut manager.sessions.get_mut(&path).expect("session").session;
    session.store_received_block(9, block_with_index_and_nonce(9, 1));
    session.register_index_task(9);
    assert!(manager.increment_index_task(9));

    manager.prune_timeouts();

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(!session.received_block.contains_key(&9));
    assert!(session.index_tasks.contains_key(&9));
    assert!(manager.global_index_tasks.is_tracked(&9));
    assert!(
        rx.try_recv().is_ok(),
        "frontier retry must bypass generic scheduling"
    );
}

#[test]
fn saturated_frontier_retry_does_not_evict_other_peer_caches() {
    let mut manager = TaskManager::new();
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now()
        .checked_sub(manager.task_timeout + Duration::from_secs(1))
        .unwrap();
    for _ in 0..MAX_CONCURRENT_TASKS {
        assert!(manager.increment_index_task(9));
    }

    let mut sessions = Vec::new();
    for number in 0..4 {
        let (mailbox, _rx) = mpsc::channel(8);
        let actor = ActorRef::new(
            ActorPath::root("test", format!("peer-frontier-cache-{number}")),
            mailbox,
            Weak::new(),
        );
        let path = insert_session(&mut manager, &actor);
        let session = &mut manager.sessions.get_mut(&path).expect("session").session;
        session.store_received_block(9, block_with_index_and_nonce(9, number));
        session.store_received_block(10, block_with_index_and_nonce(10, number));
        sessions.push(path);
    }

    manager.prune_timeouts();

    for path in sessions {
        let session = &manager.sessions.get(&path).expect("session").session;
        assert!(session.received_block.contains_key(&9));
        assert!(session.received_block.contains_key(&10));
    }
}

#[test]
fn requested_and_received_heights_share_the_peer_pipeline() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(16);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-pipeline-capacity"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;

    fill_pipeline(&mut manager, &path);

    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        session.index_tasks.len(),
        BLOCK_INDEX_PEER_PIPELINE as usize
    );
    let initial_requests = BLOCK_INDEX_PEER_PIPELINE / BLOCK_INDEX_REQUEST_BATCH;
    assert_eq!(
        manager.tick.requests, initial_requests,
        "protocol batches of the request size fill the pipeline"
    );
    assert_eq!(manager.tick.requested_heights, BLOCK_INDEX_PEER_PIPELINE);

    // The first block arrives. It is held until persistence, so it still
    // occupies a pipeline slot: no height is free, no other peer is asked
    // for it and the peer is not given a replacement range.
    let block = block_with_index_and_nonce(1, 1);
    manager.complete_inventory(&actor, block_hash(&block), Some(block.clone()), Some(1));

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(session.received_block.contains_key(&1));
    assert!(session.index_tasks.contains_key(&1));
    assert!(manager.global_index_tasks.is_tracked(&1));
    assert_eq!(
        session.index_tasks.len(),
        BLOCK_INDEX_PEER_PIPELINE as usize,
        "a received block keeps its pipeline slot until it is persisted"
    );
    assert_eq!(manager.tick.requests, initial_requests);

    // Persisting the block is what frees the height and the slot.
    manager.on_persist_completed(&block);

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(!session.received_block.contains_key(&1));
    assert!(!session.index_tasks.contains_key(&1));
    assert!(!manager.global_index_tasks.is_tracked(&1));
}

#[test]
fn peer_keeps_at_most_two_block_requests_waiting() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(16);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-two-queued-requests"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;

    assert!(request_round(&mut manager, &path));
    assert!(
        request_round(&mut manager, &path),
        "the next request waits at the peer, ready when the answer before it ends"
    );
    assert_eq!(
        manager.tick.requested_heights,
        2 * BLOCK_INDEX_REQUEST_BATCH
    );
    assert!(
        !request_round(&mut manager, &path),
        "a longer queue only delays each answer behind the ones before it"
    );

    let block = block_with_index_and_nonce(1, 1);
    manager.complete_inventory(&actor, block_hash(&block), Some(block), Some(1));

    assert_eq!(
        manager.tick.requests, 3,
        "the first block of a request frees a place in the queue"
    );
}

#[test]
fn streaming_peer_keeps_the_requests_waiting_behind_its_answer() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(16);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-streaming-its-answer"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;
    assert!(request_round(&mut manager, &path));
    assert!(request_round(&mut manager, &path));

    // The first block of the first request frees a place, which the round
    // fills at once, then more of the stream arrives. Two requests now wait
    // behind that stream at the peer.
    for index in [1, 2, BLOCK_INDEX_REQUEST_BATCH] {
        let block = block_with_index_and_nonce(index, index as u64);
        manager.complete_inventory(&actor, block_hash(&block), Some(block), Some(index));
    }
    manager.answer_timeout = Duration::ZERO;
    manager.prune_timeouts();

    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        session.queued_request_count(),
        2,
        "a peer that keeps delivering has not dropped the requests behind its answer"
    );
    assert!(
        (101..=300).all(|height| session.index_tasks.contains_key(&height)),
        "so their heights stay asked for"
    );
    assert!(!session.is_unresponsive());
}

#[test]
fn stalled_frontier_copy_goes_to_a_busy_peer_never_to_a_paused_one() {
    let mut manager = TaskManager::new();
    let (_slow_path, busy_path, _receivers) =
        stalled_run_sources(&mut manager, 9..41, FRONTIER_REDUNDANT_DELAY, 100);
    let (paused_mailbox, _paused_rx) = mpsc::channel(32);
    let paused = ActorRef::new(
        ActorPath::root("test", "peer-fell-silent"),
        paused_mailbox,
        Weak::new(),
    );
    let paused_path = insert_session(&mut manager, &paused);
    manager.with_session_mut(&paused_path, |entry, _| {
        entry.session.last_block_index = 500;
    });
    assert!(request_round(&mut manager, &busy_path));
    assert!(request_round(&mut manager, &paused_path));
    manager.answer_timeout = Duration::from_millis(1);
    std::thread::sleep(Duration::from_millis(5));
    // The busy peer is still streaming the answer its request waits behind.
    manager.with_session_mut(&busy_path, |entry, _| {
        entry.session.note_block_arrived(43);
        entry
            .session
            .store_received_block(43, block_with_index_and_nonce(43, 1));
    });

    manager.prune_timeouts();

    let busy = &manager.sessions.get(&busy_path).expect("session").session;
    assert!(
        (9..=40).all(|height| busy.index_tasks.contains_key(&height)),
        "a busy peer answers long before a silent one, so it gets the copy"
    );
    assert_eq!(
        busy.queued_request_count(),
        1,
        "the copy is the busy peer's only request; it queues behind its stream"
    );
    let paused = &manager.sessions.get(&paused_path).expect("session").session;
    assert!(paused.index_tasks.is_empty());
    assert!(paused.is_unresponsive());
    assert!(
        !request_round(&mut manager, &paused_path),
        "the heights it dropped go to the peers that answer, not back to it"
    );
}

#[test]
fn unanswered_block_request_releases_its_heights_after_the_answer_timeout() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    manager.answer_timeout = Duration::ZERO;
    let (mailbox, _rx) = mpsc::channel(16);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-never-answers"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;
    assert!(request_round(&mut manager, &path));
    assert!(manager.global_index_tasks.is_tracked(&1));

    manager.prune_timeouts();

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(session.index_tasks.is_empty());
    assert!(!manager.global_index_tasks.is_tracked(&1));
    assert_eq!(session.block_task_timeouts, 1);
    assert!(
        !session.has_unanswered_request(),
        "the dropped request is forgotten, not queued again"
    );

    assert!(
        session.is_unresponsive(),
        "a peer that fell silent sits out a pause"
    );
    assert!(
        !request_round(&mut manager, &path),
        "the lowest free heights go to the peers that answer"
    );

    manager.with_session_mut(&path, |entry, _| {
        entry
            .session
            .store_received_block(1, block_with_index_and_nonce(1, 1));
    });
    assert!(
        request_round(&mut manager, &path),
        "any block the peer delivers ends the pause"
    );
    assert!(manager.global_index_tasks.is_tracked(&1));
}

#[test]
fn persist_runs_a_request_round_for_the_peers_that_waited_for_the_height_only() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(32);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-waits-for-persisted-height"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;
    // A second peer with an empty pipeline. Heights beyond the first peer's
    // pipeline are free, so any request round would hand it a batch.
    let (other_mailbox, mut other_rx) = mpsc::channel(32);
    let other = ActorRef::new(
        ActorPath::root("test", "peer-not-waiting"),
        other_mailbox,
        Weak::new(),
    );
    let other_path = insert_session(&mut manager, &other);
    manager
        .sessions
        .get_mut(&other_path)
        .expect("session")
        .session
        .last_block_index = 100_000;

    // Steady state of a striped window: the second peer owns the runs between
    // the first peer's ones, so no height near the frontier is free.
    fill_pipelines(&mut manager, &[path.as_str(), other_path.as_str()]);
    while other_rx.try_recv().is_ok() {}
    let other_tasks = manager
        .sessions
        .get(&other_path)
        .expect("session")
        .session
        .index_tasks
        .len();
    assert_eq!(other_tasks, BLOCK_INDEX_PEER_PIPELINE as usize);

    manager.on_persist_completed(&block_with_index_and_nonce(1, 1));

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(!session.index_tasks.contains_key(&1));
    assert_eq!(
        session.index_tasks.len(),
        BLOCK_INDEX_PEER_PIPELINE as usize - 1,
        "a single freed slot is still coalesced with the next ones"
    );
    let other_session = &manager.sessions.get(&other_path).expect("session").session;
    assert_eq!(
        other_session.index_tasks.len(),
        other_tasks,
        "nothing changed for a peer that did not wait for the height"
    );
    assert!(
        other_rx.try_recv().is_err(),
        "the uninvolved peer waits for the timer round"
    );
}

#[test]
fn header_answer_cannot_lower_a_peer_below_its_advertised_height() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 1_000;
    let (mailbox, _rx) = mpsc::channel(64);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-answers-old-headers"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;

    // The peer answered a header request for an old range; its last header
    // is what the remote node reports as a height hint.
    manager.update_session(&actor, 1_500);

    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        session.last_block_index, 100_000,
        "a range the peer served must not become its height"
    );
    assert_eq!(
        session.index_tasks.len(),
        BLOCK_INDEX_REQUEST_BATCH as usize,
        "one request per round; the next one waits for the first block"
    );
    fill_pipeline(&mut manager, &path);
    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(
        session
            .index_tasks
            .contains_key(&(1_000 + BLOCK_INDEX_PEER_PIPELINE)),
        "the peer keeps receiving blocks up to its pipeline"
    );
}

#[test]
fn duplicate_of_a_held_block_keeps_its_height_tracked() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (holder_mailbox, _holder_rx) = mpsc::channel(32);
    let holder = ActorRef::new(
        ActorPath::root("test", "peer-holds-block"),
        holder_mailbox,
        Weak::new(),
    );
    let holder_path = insert_session(&mut manager, &holder);
    manager
        .sessions
        .get_mut(&holder_path)
        .expect("session")
        .session
        .last_block_index = 100_000;
    let (other_mailbox, _other_rx) = mpsc::channel(32);
    let other = ActorRef::new(
        ActorPath::root("test", "peer-duplicate-block"),
        other_mailbox,
        Weak::new(),
    );
    let other_path = insert_session(&mut manager, &other);
    manager
        .sessions
        .get_mut(&other_path)
        .expect("session")
        .session
        .last_block_index = 100_000;

    let block = block_with_index_and_nonce(1, 1);
    let hash = block_hash(&block);
    manager
        .sessions
        .get_mut(&holder_path)
        .expect("session")
        .session
        .register_index_task(1);
    assert!(manager.increment_index_task(1));
    manager.complete_inventory(&holder, hash, Some(block.clone()), Some(1));
    assert!(manager.global_index_tasks.is_tracked(&1));

    // A second peer had asked for the same height. Its copy is dropped as a
    // duplicate before it reaches the task manager: no block, just the index.
    manager
        .sessions
        .get_mut(&other_path)
        .expect("session")
        .session
        .register_index_task(1);
    assert!(manager.increment_index_task(1));
    manager.complete_inventory(&other, hash, None, Some(1));

    let holder_session = &manager.sessions.get(&holder_path).expect("session").session;
    let other_session = &manager.sessions.get(&other_path).expect("session").session;
    assert!(holder_session.index_tasks.contains_key(&1));
    assert!(!other_session.index_tasks.contains_key(&1));
    assert!(
        manager.global_index_tasks.is_tracked(&1),
        "the held block must not look missing"
    );

    manager.with_session_mut(&other_path, |entry, this| {
        this.request_tasks_entry(entry);
    });
    let other_session = &manager.sessions.get(&other_path).expect("session").session;
    assert!(
        !other_session.index_tasks.contains_key(&1),
        "no peer may be asked again for a block that is already held"
    );

    manager.on_persist_completed(&block);
    assert!(!manager.global_index_tasks.is_tracked(&1));
}

#[test]
fn short_free_runs_are_coalesced_while_blocks_are_in_flight() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(32);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-coalesced-run"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;

    // Other peers fill the window except for its last ten heights.
    for index in 1..=BLOCK_INDEX_LOOKAHEAD - 10 {
        assert!(manager.increment_index_task(index));
    }
    manager.with_session_mut(&path, |entry, this| {
        this.request_tasks_entry(entry);
    });
    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(
        session.index_tasks.is_empty(),
        "a run shorter than the minimum must wait for more free heights"
    );
    assert_eq!(manager.tick.requests, 0);

    // Twenty-two more heights are released at the top of the window.
    let first_free = BLOCK_INDEX_LOOKAHEAD - 31;
    for index in first_free..=BLOCK_INDEX_LOOKAHEAD - 10 {
        manager.global_index_tasks.remove(&index);
    }
    manager.with_session_mut(&path, |entry, this| {
        this.request_tasks_entry(entry);
    });

    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        session.index_tasks.len(),
        32,
        "one request covers the whole free run"
    );
    assert!(session.index_tasks.contains_key(&first_free));
    assert!(session.index_tasks.contains_key(&BLOCK_INDEX_LOOKAHEAD));
    assert_eq!(manager.tick.requests, 1, "one request covers the whole run");
}

#[test]
fn free_height_near_the_frontier_is_requested_at_once() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    let (mailbox, _rx) = mpsc::channel(32);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-frontier-hole"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;

    // A hole of 31 heights sits right behind the frontier; the rest of the
    // window is already requested.
    for index in 40..=8 + BLOCK_INDEX_LOOKAHEAD {
        assert!(manager.increment_index_task(index));
    }
    manager.with_session_mut(&path, |entry, this| {
        this.request_tasks_entry(entry);
    });

    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(session.index_tasks.len(), 31);
    assert!(session.index_tasks.contains_key(&9));
    assert!(session.index_tasks.contains_key(&39));
    assert!(!session.index_tasks.contains_key(&40));
}

#[test]
fn short_hole_inside_the_window_is_skipped_in_favour_of_a_longer_run() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(32);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-mid-window-hole"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;

    for index in 1..=500 {
        assert!(manager.increment_index_task(index));
    }
    for index in 511..=600 {
        assert!(manager.increment_index_task(index));
    }
    fill_pipeline(&mut manager, &path);

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(
        !session.index_tasks.contains_key(&501),
        "a short run far from the frontier is not worth a round trip"
    );
    assert_eq!(
        session.index_tasks.len(),
        BLOCK_INDEX_PEER_PIPELINE as usize
    );
    assert!(session.index_tasks.contains_key(&601));
    assert!(
        session
            .index_tasks
            .contains_key(&(600 + BLOCK_INDEX_PEER_PIPELINE))
    );
    assert!(
        !session
            .index_tasks
            .contains_key(&(601 + BLOCK_INDEX_PEER_PIPELINE))
    );
}

#[test]
fn full_pipeline_still_requests_a_frontier_hole() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    let (mailbox, _rx) = mpsc::channel(32);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-full-pipeline-hole"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    let span_end = 9 + BLOCK_INDEX_URGENT_SPAN;
    manager.with_session_mut(&path, |entry, _this| {
        entry.session.last_block_index = 100_000;
        // A full pipeline of heights beyond the frontier span.
        for index in span_end..span_end + BLOCK_INDEX_PEER_PIPELINE {
            entry.session.register_index_task(index);
        }
    });
    for index in span_end..span_end + BLOCK_INDEX_PEER_PIPELINE {
        assert!(manager.increment_index_task(index));
    }
    // Everything behind it is owned by other peers except the frontier.
    for index in 10..span_end {
        assert!(manager.increment_index_task(index));
    }

    manager.with_session_mut(&path, |entry, this| {
        this.request_tasks_entry(entry);
    });

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(
        session.index_tasks.contains_key(&9),
        "a frontier hole must not wait for a deep pipeline slot"
    );
    assert_eq!(
        session.index_tasks.len(),
        BLOCK_INDEX_PEER_PIPELINE as usize + 1
    );
    assert_eq!(manager.tick.requests, 1);
    assert_eq!(manager.tick.requested_heights, 1);
}

#[test]
fn deep_refills_wait_for_a_run_of_free_pipeline_slots() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(64);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-coalesced-refill"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .last_block_index = 100_000;
    fill_pipeline(&mut manager, &path);
    // Other peers own everything up to well past the frontier span, so the
    // only free heights are the slots persistence opens in this pipeline.
    let first_free = BLOCK_INDEX_PEER_PIPELINE + 2 * BLOCK_INDEX_URGENT_SPAN + 1;
    for index in BLOCK_INDEX_PEER_PIPELINE + 1..first_free {
        assert!(manager.increment_index_task(index));
    }

    // Fifteen persisted blocks each free one slot; none is worth a request.
    for index in 1..BLOCK_INDEX_MIN_REQUEST_RUN {
        manager.on_persist_completed(&block_with_index_and_nonce(index, 1));
    }
    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        session.index_tasks.len(),
        BLOCK_INDEX_PEER_PIPELINE as usize - (BLOCK_INDEX_MIN_REQUEST_RUN as usize - 1)
    );
    assert_eq!(
        manager.tick.requests,
        BLOCK_INDEX_PEER_PIPELINE / BLOCK_INDEX_REQUEST_BATCH
    );

    // The sixteenth free slot completes a run: one request for all of them.
    manager.on_persist_completed(&block_with_index_and_nonce(BLOCK_INDEX_MIN_REQUEST_RUN, 1));

    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        session.index_tasks.len(),
        BLOCK_INDEX_PEER_PIPELINE as usize
    );
    assert!(session.index_tasks.contains_key(&first_free));
    assert!(
        session
            .index_tasks
            .contains_key(&(first_free + BLOCK_INDEX_MIN_REQUEST_RUN - 1))
    );
    assert!(
        !session
            .index_tasks
            .contains_key(&(first_free + BLOCK_INDEX_MIN_REQUEST_RUN))
    );
    assert_eq!(
        manager.tick.requests,
        BLOCK_INDEX_PEER_PIPELINE / BLOCK_INDEX_REQUEST_BATCH + 1
    );
    assert_eq!(
        manager.tick.requested_heights,
        BLOCK_INDEX_PEER_PIPELINE + BLOCK_INDEX_MIN_REQUEST_RUN
    );
}

/// Two peers that can both serve height 9. The first has been waiting for
/// it on its only request for `waited`; the receivers are returned so the
/// peer mailboxes stay open.
fn frontier_sources(
    manager: &mut TaskManager,
    waited: Duration,
) -> (String, String, Vec<Box<dyn std::any::Any>>) {
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now();

    let mut paths = Vec::new();
    let mut receivers: Vec<Box<dyn std::any::Any>> = Vec::new();
    for name in ["peer-slow-frontier", "peer-second-source"] {
        let (mailbox, rx) = mpsc::channel(32);
        receivers.push(Box::new(rx));
        let actor = ActorRef::new(ActorPath::root("test", name), mailbox, Weak::new());
        let path = insert_session(manager, &actor);
        manager
            .sessions
            .get_mut(&path)
            .expect("session")
            .session
            .last_block_index = 20;
        paths.push(path);
    }
    let slow = &mut manager
        .sessions
        .get_mut(&paths[0])
        .expect("slow session")
        .session;
    slow.register_index_task(9);
    slow.index_tasks
        .insert(9, std::time::Instant::now().checked_sub(waited).unwrap());
    assert!(manager.increment_index_task(9));
    (paths[0].clone(), paths[1].clone(), receivers)
}

#[test]
fn slow_frontier_source_gets_a_second_peer() {
    let mut manager = TaskManager::new();
    let (_slow_path, fast_path, _receivers) =
        frontier_sources(&mut manager, FRONTIER_REDUNDANT_DELAY);

    manager.prune_timeouts();

    assert_eq!(
        manager.global_index_tasks.count(&9),
        2,
        "a height blocking the chain must not depend on one slow peer"
    );
    assert!(
        manager
            .sessions
            .get(&fast_path)
            .expect("second source")
            .session
            .index_tasks
            .contains_key(&9)
    );
    assert_eq!(
        manager.tick.requests, 2,
        "one redundant copy, one fresh run"
    );
}

#[test]
fn fresh_frontier_request_keeps_its_single_source() {
    let mut manager = TaskManager::new();
    let (_, fast_path, _receivers) = frontier_sources(&mut manager, Duration::from_millis(500));

    manager.prune_timeouts();

    assert_eq!(manager.global_index_tasks.count(&9), 1);
    assert!(
        !manager
            .sessions
            .get(&fast_path)
            .expect("second source")
            .session
            .index_tasks
            .contains_key(&9)
    );
}

#[test]
fn held_frontier_block_is_not_requested_from_a_second_peer() {
    let mut manager = TaskManager::new();
    let (slow_path, fast_path, _receivers) =
        frontier_sources(&mut manager, FRONTIER_REDUNDANT_DELAY);
    let slow = &mut manager
        .sessions
        .get_mut(&slow_path)
        .expect("slow session")
        .session;
    slow.store_received_block(9, block_with_index_and_nonce(9, 1));

    manager.prune_timeouts();

    assert_eq!(
        manager.global_index_tasks.count(&9),
        1,
        "a held block waits for persistence, not for a peer"
    );
    assert!(
        !manager
            .sessions
            .get(&fast_path)
            .expect("second source")
            .session
            .index_tasks
            .contains_key(&9)
    );
}

#[test]
fn stalled_frontier_request_keeps_its_source_and_gains_a_second_one() {
    let mut manager = TaskManager::new();
    // Long past the redundancy delay, still inside the ordinary task timeout.
    let waited = manager.task_timeout - Duration::from_secs(1);
    let (slow_path, fast_path, _receivers) = frontier_sources(&mut manager, waited);
    manager.with_session_mut(&slow_path, |entry, _this| {
        let slow = &mut entry.session;
        // The next height is already held; only its predecessor is missing.
        slow.register_index_task(10);
        slow.index_tasks
            .insert(10, std::time::Instant::now().checked_sub(waited).unwrap());
        slow.store_received_block(10, block_with_index_and_nonce(10, 1));
    });
    assert!(manager.increment_index_task(10));

    manager.prune_timeouts();

    assert_eq!(
        manager.global_index_tasks.count(&9),
        2,
        "the slow peer keeps its request and a second peer is asked as well"
    );
    let slow = &manager
        .sessions
        .get(&slow_path)
        .expect("slow session")
        .session;
    assert!(
        slow.index_tasks.contains_key(&9),
        "a slow answer is never discarded: the peer serves requests in order"
    );
    assert!(
        slow.index_tasks.contains_key(&10),
        "a held block keeps its task however long persistence takes"
    );
    assert!(slow.received_block.contains_key(&10));
    let fast = &manager
        .sessions
        .get(&fast_path)
        .expect("fast session")
        .session;
    assert!(fast.index_tasks.contains_key(&9));
    assert!(!fast.index_tasks.contains_key(&10));
}

#[test]
fn stalled_frontier_copy_bypasses_the_queue_limit_for_the_peer_that_owes_the_least() {
    let mut manager = TaskManager::new();
    let (_slow_path, idle_path, _receivers) =
        stalled_run_sources(&mut manager, 9..41, FRONTIER_REDUNDANT_DELAY, 100);
    // The only idle peer sits out a pause, so every peer left is at the limit.
    manager.with_session_mut(&idle_path, |entry, _| {
        entry
            .session
            .note_unanswered_timeout(Duration::from_secs(15), Duration::MAX);
    });
    let mut receivers: Vec<Box<dyn std::any::Any>> = Vec::new();
    let mut paths = Vec::new();
    for (name, owed) in [
        ("peer-fuller-queue", 200u32),
        ("peer-full-queue", 100),
        ("peer-longer-wait", 150),
    ] {
        let (mailbox, rx) = mpsc::channel(32);
        receivers.push(Box::new(rx));
        let actor = ActorRef::new(ActorPath::root("test", name), mailbox, Weak::new());
        let path = insert_session(&mut manager, &actor);
        manager.with_session_mut(&path, |entry, this| {
            entry.session.last_block_index = 5000;
            for start in (1000..1000 + owed).step_by(100) {
                let count = (1000 + owed - start).min(100);
                entry.session.note_index_request(start, count);
                for height in start..start + count {
                    assert!(this.increment_index_task(height));
                    entry.session.register_index_task(height);
                }
            }
        });
        paths.push(path);
    }
    let [fuller_path, full_path, longer_path] =
        [paths[0].as_str(), paths[1].as_str(), paths[2].as_str()];

    manager.prune_timeouts();

    // Three peers take a share of the 32 heights: 11, 11 and 10.
    let full = &manager.sessions.get(full_path).expect("session").session;
    assert!(
        (9..20).all(|height| full.index_tasks.contains_key(&height)),
        "the first slice goes to the peer that owes the fewest heights, full queue or not"
    );
    assert_eq!(
        full.queued_request_count(),
        2,
        "whatever the queue limit that holds the regular rounds back"
    );
    let longer = &manager.sessions.get(longer_path).expect("session").session;
    assert!((20..31).all(|height| longer.index_tasks.contains_key(&height)));
    let fuller = &manager.sessions.get(fuller_path).expect("session").session;
    assert!(
        (31..=40).all(|height| fuller.index_tasks.contains_key(&height)),
        "the rest of the run goes to the next peer: no connection carries it alone"
    );
    assert_eq!(fuller.queued_request_count(), 3);
    assert!(
        !(20..=40).any(|height| full.index_tasks.contains_key(&height)),
        "and one peer gets at most one hedge per tick"
    );
}

#[test]
fn heights_go_to_the_peer_whose_queue_drains_first() {
    let mut manager = TaskManager::new();
    let mut paths = Vec::new();
    let mut receivers: Vec<Box<dyn std::any::Any>> = Vec::new();
    for (name, owed, rate) in [
        ("peer-slow-short-queue", 100u32, 10.0),
        ("peer-fast-long-queue", 400, 200.0),
        ("peer-idle", 0, 0.0),
        ("peer-unmeasured", 200, 0.0),
    ] {
        let (mailbox, rx) = mpsc::channel(32);
        receivers.push(Box::new(rx));
        let actor = ActorRef::new(ActorPath::root("test", name), mailbox, Weak::new());
        let path = insert_session(&mut manager, &actor);
        manager.with_session_mut(&path, |entry, this| {
            entry.session.set_stream_rate(rate);
            for height in 5000..5000 + owed {
                assert!(this.increment_index_task(height));
                entry.session.register_index_task(height);
            }
        });
        paths.push(path);
    }
    let [slow_path, fast_path, idle_path, unmeasured_path] = [
        paths[0].as_str(),
        paths[1].as_str(),
        paths[2].as_str(),
        paths[3].as_str(),
    ];

    // The slow peer owes a quarter of the fast one but needs 4 s for it at
    // the floor used for an unmeasured peer, the fast one 2 s, and an
    // unmeasured peer 8 s for what it holds here.
    let expected = vec![
        idle_path.to_string(),
        fast_path.to_string(),
        slow_path.to_string(),
        unmeasured_path.to_string(),
    ];
    assert_eq!(manager.ordered_sessions(), expected);
    assert_eq!(manager.hedge_sessions(), expected);
}

#[test]
fn slow_peer_owes_only_a_few_seconds_of_work() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let mut paths = Vec::new();
    let (mailbox, _rx) = mpsc::channel(32);
    let slow = ActorRef::new(
        ActorPath::root("test", "peer-slow-pace"),
        mailbox,
        Weak::new(),
    );
    paths.push(insert_session(&mut manager, &slow));
    let (mailbox, _rx) = mpsc::channel(32);
    let fast = ActorRef::new(
        ActorPath::root("test", "peer-fast-pace"),
        mailbox,
        Weak::new(),
    );
    paths.push(insert_session(&mut manager, &fast));
    for (path, rate) in [(&paths[0], 10.0), (&paths[1], 300.0)] {
        manager.with_session_mut(path, |entry, _| {
            entry.session.last_block_index = 100_000;
            entry.session.set_stream_rate(rate);
        });
    }

    fill_pipeline(&mut manager, &paths[0]);
    fill_pipeline(&mut manager, &paths[1]);

    let slow = &manager.sessions.get(&paths[0]).expect("session").session;
    assert_eq!(
        slow.index_tasks.len(),
        BLOCK_INDEX_URGENT_SPAN as usize,
        "the pace caps ordinary work; the urgent frontier span still admits a hole"
    );
    let fast = &manager.sessions.get(&paths[1]).expect("session").session;
    assert_eq!(
        fast.index_tasks.len(),
        BLOCK_INDEX_PEER_PIPELINE as usize,
        "a fast peer still gets the whole pipeline"
    );
}

#[test]
fn stalled_frontier_height_never_gets_more_than_three_sources() {
    let mut manager = TaskManager::new();
    let (slow_path, _fast_path, _receivers) =
        frontier_sources(&mut manager, FRONTIER_REDUNDANT_DELAY);
    let mut extra = Vec::new();
    for name in ["peer-third-source", "peer-fourth-source"] {
        let (mailbox, rx) = mpsc::channel(32);
        extra.push(Box::new(rx));
        let actor = ActorRef::new(ActorPath::root("test", name), mailbox, Weak::new());
        let path = insert_session(&mut manager, &actor);
        manager
            .sessions
            .get_mut(&path)
            .expect("session")
            .session
            .last_block_index = 20;
    }

    let age_request = |manager: &mut TaskManager, waited: Duration| {
        for entry in manager.sessions.values_mut() {
            if let Some(at) = entry.session.index_tasks.get_mut(&9) {
                *at = std::time::Instant::now() - waited;
            }
        }
    };
    let reinforce = |manager: &mut TaskManager| {
        let peers = manager.hedge_sessions();
        manager.reinforce_stalled_frontier_requests(9, &peers);
    };

    reinforce(&mut manager);
    assert_eq!(manager.global_index_tasks.count(&9), 2);
    age_request(&mut manager, FRONTIER_REDUNDANT_DELAY);
    reinforce(&mut manager);
    assert_eq!(
        manager.global_index_tasks.count(&9),
        2,
        "two sources cover a slow request; a third waits longer"
    );
    age_request(&mut manager, FRONTIER_EXTRA_SOURCE_DELAY);
    reinforce(&mut manager);
    assert_eq!(manager.global_index_tasks.count(&9), MAX_CONCURRENT_TASKS);
    age_request(&mut manager, FRONTIER_EXTRA_SOURCE_DELAY);
    reinforce(&mut manager);
    assert_eq!(
        manager.global_index_tasks.count(&9),
        MAX_CONCURRENT_TASKS,
        "the redundancy is bounded even if the height keeps stalling"
    );
    assert!(
        manager
            .sessions
            .get(&slow_path)
            .expect("slow session")
            .session
            .index_tasks
            .contains_key(&9)
    );
}

#[test]
fn late_copy_of_a_tracked_height_is_kept_and_ends_the_other_requests() {
    let mut manager = TaskManager::new();
    let (slow_path, fast_path, _receivers) =
        frontier_sources(&mut manager, FRONTIER_REDUNDANT_DELAY);
    let (mailbox, _rx) = mpsc::channel(32);
    let late = ActorRef::new(
        ActorPath::root("test", "peer-late-copy"),
        mailbox,
        Weak::new(),
    );
    let late_path = insert_session(&mut manager, &late);
    let block = block_with_index_and_nonce(9, 1);

    manager.complete_inventory(&late, block_hash(&block), Some(block), Some(9));

    let late_session = &manager.sessions.get(&late_path).expect("session").session;
    assert!(
        late_session.received_block.contains_key(&9),
        "the height is tracked, so the copy answers a pending request"
    );
    assert!(late_session.index_tasks.contains_key(&9));
    for path in [&slow_path, &fast_path] {
        assert!(
            !manager
                .sessions
                .get(path)
                .expect("session")
                .session
                .index_tasks
                .contains_key(&9)
        );
    }
    assert_eq!(manager.global_index_tasks.count(&9), 1);
}

#[test]
fn unsolicited_block_drops_nothing_and_requests_nothing() {
    let mut manager = TaskManager::new();
    let (_slow_path, _fast_path, _receivers) =
        frontier_sources(&mut manager, FRONTIER_REDUNDANT_DELAY);
    let (mailbox, mut rx) = mpsc::channel(32);
    let stranger = ActorRef::new(
        ActorPath::root("test", "peer-unsolicited"),
        mailbox,
        Weak::new(),
    );
    let stranger_path = insert_session(&mut manager, &stranger);
    let block = block_with_index_and_nonce(40_000, 1);

    manager.complete_inventory(&stranger, block_hash(&block), Some(block), Some(40_000));

    let session = &manager
        .sessions
        .get(&stranger_path)
        .expect("session")
        .session;
    assert!(!session.received_block.contains_key(&40_000));
    assert!(!manager.global_index_tasks.is_tracked(&40_000));
    assert!(
        rx.try_recv().is_err(),
        "a payload nobody asked for is no reason to ask for more"
    );
    assert_eq!(manager.global_index_tasks.count(&9), 1);
}

/// Two peers at height `peer_height`; the first is asked for `requested`
/// heights `waited` ago, the second has nothing in flight. Persisted height is
/// 8, so height 9 is the frontier. The receivers are returned so the peer
/// mailboxes stay open.
fn stalled_run_sources(
    manager: &mut TaskManager,
    requested: std::ops::Range<u32>,
    waited: Duration,
    peer_height: u32,
) -> (String, String, Vec<Box<dyn std::any::Any>>) {
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now();

    let mut paths = Vec::new();
    let mut receivers: Vec<Box<dyn std::any::Any>> = Vec::new();
    for name in ["peer-stalled-run", "peer-second-run-source"] {
        let (mailbox, rx) = mpsc::channel(32);
        receivers.push(Box::new(rx));
        let actor = ActorRef::new(ActorPath::root("test", name), mailbox, Weak::new());
        let path = insert_session(manager, &actor);
        manager.with_session_mut(&path, |entry, _this| {
            entry.session.last_block_index = peer_height;
        });
        paths.push(path);
    }

    let requested_at = std::time::Instant::now().checked_sub(waited).unwrap();
    manager.with_session_mut(&paths[0], |entry, this| {
        for height in requested.clone() {
            entry.session.index_tasks.insert(height, requested_at);
            assert!(this.increment_index_task(height));
        }
    });
    (paths[0].clone(), paths[1].clone(), receivers)
}

#[test]
fn stalled_frontier_run_is_requested_again_as_one_request() {
    let mut manager = TaskManager::new();
    let (_slow_path, fast_path, _receivers) =
        stalled_run_sources(&mut manager, 9..41, FRONTIER_REDUNDANT_DELAY, 100);

    manager.prune_timeouts();

    let fast = &manager.sessions.get(&fast_path).expect("session").session;
    assert!(
        (9..=40).all(|height| fast.index_tasks.contains_key(&height)),
        "the whole range the slow peer did not answer gets a second source"
    );
    assert_eq!(
        manager.global_index_tasks.count(&25),
        2,
        "every height of the run is now requested from two peers"
    );
    // The copy, then the fresh run 41..=100 from the regular request round.
    assert_eq!(manager.tick.requests, 2);
    assert_eq!(
        manager.tick.requested_heights,
        32 + 60,
        "one request covers the stalled run, not one height per tick"
    );
}

#[test]
fn stalled_runs_longer_than_a_batch_are_split_into_protocol_batches() {
    let mut manager = TaskManager::new();
    let end = 9 + BLOCK_INDEX_REDUNDANT_SPAN;
    let (slow_path, fast_path, _receivers) =
        stalled_run_sources(&mut manager, 9..end, FRONTIER_REDUNDANT_DELAY, end + 59);

    manager.prune_timeouts();

    let fast = &manager.sessions.get(&fast_path).expect("session").session;
    assert!(
        (9..9 + BLOCK_INDEX_REQUEST_BATCH).all(|height| fast.index_tasks.contains_key(&height)),
        "a copy never asks for more than one protocol batch, so the span takes two"
    );
    assert_eq!(fast.queued_request_count(), 2, "and that fills the queue");
    // The copy, then the heights above the span from the regular request round
    // that follows it, up to the peer's height: a peer gets one hedge per tick
    // so the stalled run is spread across providers rather than queuing every
    // slice behind the same peer.
    assert_eq!(manager.tick.requests, 2);
    assert_eq!(
        manager.tick.requested_heights,
        BLOCK_INDEX_REQUEST_BATCH + 60,
        "one request covers the first batch of the stalled run, not one height per tick"
    );

    // The first batch has a source that began to answer, but once every copy
    // has had the batch for as long as a lost request takes to notice, a
    // third peer is asked for it, in one protocol batch, even though the
    // second source still streams.
    manager.with_session_mut(&fast_path, |entry, _| entry.session.note_block_arrived(9));
    let (third_mailbox, _third_rx) = mpsc::channel(32);
    let third = ActorRef::new(
        ActorPath::root("test", "peer-third-source"),
        third_mailbox,
        Weak::new(),
    );
    let third_path = insert_session(&mut manager, &third);
    manager.with_session_mut(&third_path, |entry, _| {
        entry.session.last_block_index = end + 59;
    });
    for path in [&slow_path, &fast_path] {
        manager.with_session_mut(path, |entry, _| {
            for at in entry.session.index_tasks.values_mut() {
                *at = std::time::Instant::now() - FRONTIER_EXTRA_SOURCE_DELAY;
            }
        });
    }
    manager.tick = Default::default();
    manager.prune_timeouts();

    let third = &manager.sessions.get(&third_path).expect("session").session;
    assert!(
        (9..9 + BLOCK_INDEX_REQUEST_BATCH).all(|height| third.index_tasks.contains_key(&height)),
        "a stalled run may have up to MAX_CONCURRENT_TASKS sources"
    );
    assert_eq!(manager.global_index_tasks.count(&9), 3, "and never more");
}

#[test]
fn advancing_frontier_gets_no_redundant_copies() {
    let mut manager = TaskManager::new();
    let (slow_path, fast_path, _receivers) =
        stalled_run_sources(&mut manager, 10..41, FRONTIER_REDUNDANT_DELAY, 100);
    // The frontier block itself has arrived and only waits for persistence.
    manager.with_session_mut(&slow_path, |entry, this| {
        entry.session.register_index_task(9);
        entry
            .session
            .store_received_block(9, block_with_index_and_nonce(9, 1));
        assert!(this.increment_index_task(9));
    });

    manager.prune_timeouts();

    let fast = &manager.sessions.get(&fast_path).expect("session").session;
    assert!(
        (9..=40).all(|height| !fast.index_tasks.contains_key(&height)),
        "copies would only take download capacity from the peers in flight"
    );
    // Only the fresh run behind the slow peer's range.
    assert_eq!(manager.tick.requests, 1);
    assert_eq!(manager.tick.requested_heights, 60);
}

#[test]
fn request_round_stripes_the_window_across_providers() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let mut paths = Vec::new();
    let mut receivers: Vec<Box<dyn std::any::Any>> = Vec::new();
    for name in ["peer-first-provider", "peer-second-provider"] {
        let (mailbox, rx) = mpsc::channel(64);
        receivers.push(Box::new(rx));
        let actor = ActorRef::new(ActorPath::root("test", name), mailbox, Weak::new());
        let path = insert_session(&mut manager, &actor);
        manager
            .sessions
            .get_mut(&path)
            .expect("session")
            .session
            .last_block_index = 100_000;
        paths.push(path);
    }
    // Timer rounds: both providers are known when the first one is asked, and
    // every request is answered before the next round.
    fill_pipelines(&mut manager, &[paths[0].as_str(), paths[1].as_str()]);

    let first = &manager.sessions.get(&paths[0]).expect("session").session;
    let second = &manager.sessions.get(&paths[1]).expect("session").session;
    // The frontier run belongs to the first peer and the run behind it to
    // the second, so both serve heights the chain persists next. One request
    // per round makes the peers alternate: each takes the first run the
    // other one left free.
    assert!(first.index_tasks.contains_key(&1));
    assert!(first.index_tasks.contains_key(&100));
    assert!(!first.index_tasks.contains_key(&101));
    assert!(first.index_tasks.contains_key(&201));
    assert!(!first.index_tasks.contains_key(&301));
    assert!(first.index_tasks.contains_key(&401));
    assert!(!second.index_tasks.contains_key(&100));
    assert!(second.index_tasks.contains_key(&101));
    assert!(second.index_tasks.contains_key(&200));
    assert!(!second.index_tasks.contains_key(&201));
    assert!(second.index_tasks.contains_key(&301));
    assert!(!second.index_tasks.contains_key(&401));
    assert!(second.index_tasks.contains_key(&501));
    assert_eq!(first.index_tasks.len(), BLOCK_INDEX_PEER_PIPELINE as usize);
    assert_eq!(second.index_tasks.len(), BLOCK_INDEX_PEER_PIPELINE as usize);
    assert_eq!(
        manager.global_index_tasks.len(),
        2 * BLOCK_INDEX_PEER_PIPELINE as usize,
        "both pipelines are filled without a height requested twice"
    );
}

#[tokio::test]
async fn timed_out_block_peer_does_not_reclaim_batch_before_other_peers() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now();

    let (timed_out_mailbox, mut timed_out_rx) = mpsc::channel(32);
    let timed_out_actor = ActorRef::new(
        ActorPath::root("test", "peer-timed-out-batch"),
        timed_out_mailbox,
        Weak::new(),
    );
    let timed_out_path = insert_session(&mut manager, &timed_out_actor);
    let (healthy_mailbox, mut healthy_rx) = mpsc::channel(32);
    let healthy_actor = ActorRef::new(
        ActorPath::root("test", "peer-healthy-batch"),
        healthy_mailbox,
        Weak::new(),
    );
    let healthy_path = insert_session(&mut manager, &healthy_actor);

    for path in [&timed_out_path, &healthy_path] {
        manager
            .sessions
            .get_mut(path)
            .expect("session")
            .session
            .last_block_index = 20;
    }
    let timed_out_session = &mut manager
        .sessions
        .get_mut(&timed_out_path)
        .expect("timed out session")
        .session;
    timed_out_session.index_tasks.insert(
        9,
        std::time::Instant::now()
            .checked_sub(manager.task_timeout + Duration::from_secs(1))
            .unwrap(),
    );
    assert!(manager.increment_index_task(9));

    manager.prune_timeouts();

    let timed_out_session = &manager
        .sessions
        .get(&timed_out_path)
        .expect("timed out session")
        .session;
    assert!(timed_out_session.index_tasks.is_empty());
    assert!(
        timed_out_rx.try_recv().is_err(),
        "the timed out peer must cool down for this scheduling round"
    );
    let healthy_session = &manager
        .sessions
        .get(&healthy_path)
        .expect("healthy session")
        .session;
    assert!(healthy_session.index_tasks.contains_key(&9));
    assert!(manager.global_index_tasks.is_tracked(&9));
    assert!(
        healthy_rx.try_recv().is_ok(),
        "a healthy peer must be allowed to take over the expired batch"
    );
}

#[test]
fn persist_completed_disconnects_mismatched_cached_block() {
    let mut manager = TaskManager::new();
    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-persist-mismatch"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    let stored = block_with_index_and_nonce(9, 1);
    manager
        .sessions
        .get_mut(&path)
        .expect("session")
        .session
        .store_received_block(9, stored);
    let persisted = block_with_index_and_nonce(9, 2);

    manager.on_persist_completed(&persisted);

    assert!(rx.try_recv().is_ok());
    assert!(
        manager
            .sessions
            .get(&path)
            .expect("session")
            .session
            .received_block
            .is_empty()
    );
}

#[test]
fn complete_inventory_clears_task_entries_from_all_sessions() {
    let mut manager = TaskManager::new();
    let hash = UInt256::from([11u8; 32]);

    let mut actors = Vec::new();
    for number in 0..2 {
        let (mailbox, _rx) = mpsc::channel(8);
        let actor = ActorRef::new(
            ActorPath::root("test", format!("peer-completion-{number}")),
            mailbox,
            Weak::new(),
        );
        let path = insert_session(&mut manager, &actor);
        let session = &mut manager.sessions.get_mut(&path).expect("session").session;
        session.register_inv_task(hash);
        session.register_index_task(7);
        assert!(manager.increment_inv_task(hash));
        assert!(manager.increment_index_task(7));
        actors.push(actor);
    }

    // C# v3.11.2 OnTaskCompleted: completion fully releases the global slots
    // and clears the entry from every session, not only the sender's.
    manager.complete_inventory(&actors[0], hash, None, Some(7));

    assert!(!manager.global_inv_tasks.is_tracked(&hash));
    assert!(!manager.global_index_tasks.is_tracked(&7));
    for entry in manager.sessions.values() {
        assert!(!entry.session.inv_tasks.contains_key(&hash));
        assert!(!entry.session.index_tasks.contains_key(&7));
    }
}

#[test]
fn timer_prefers_peers_with_fewer_timed_out_block_tasks() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now();

    let (busy_mailbox, _busy_rx) = mpsc::channel(32);
    let busy_actor = ActorRef::new(
        ActorPath::root("test", "peer-many-timeouts"),
        busy_mailbox,
        Weak::new(),
    );
    let busy_path = insert_session(&mut manager, &busy_actor);
    {
        let session = &mut manager
            .sessions
            .get_mut(&busy_path)
            .expect("session")
            .session;
        session.last_block_index = 12;
        session.block_task_timeouts = 5;
    }

    let (fresh_mailbox, _fresh_rx) = mpsc::channel(32);
    let fresh_actor = ActorRef::new(
        ActorPath::root("test", "peer-fresh"),
        fresh_mailbox,
        Weak::new(),
    );
    let fresh_path = insert_session(&mut manager, &fresh_actor);
    {
        let session = &mut manager
            .sessions
            .get_mut(&fresh_path)
            .expect("session")
            .session;
        session.last_block_index = 10;
        session.block_task_timeouts = 0;
    }

    manager.prune_timeouts();

    // The fresh peer is scheduled first and takes the frontier heights; the
    // peer with timeouts starts after them.
    let fresh = &manager.sessions.get(&fresh_path).expect("session").session;
    let busy = &manager.sessions.get(&busy_path).expect("session").session;
    assert!(
        fresh.index_tasks.contains_key(&9),
        "the peer with fewer timeouts must be scheduled first"
    );
    assert!(!busy.index_tasks.contains_key(&9));
    assert!(
        busy.index_tasks.contains_key(&11),
        "the peer with more timeouts must start after the fresh peer"
    );
    assert!(!fresh.index_tasks.contains_key(&11));
}

#[tokio::test]
async fn request_tasks_does_not_re_request_hashes_already_in_flight() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let hash = UInt256::from([12u8; 32]);
    let other = UInt256::from([13u8; 32]);

    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-available-in-flight"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    {
        let session = &mut manager.sessions.get_mut(&path).expect("session").session;
        session.available_tasks.insert(hash);
        session.available_tasks.insert(other);
        session.register_inv_task(hash);
    }
    assert!(manager.increment_inv_task(hash));

    manager.with_session_mut(&path, |entry, this| {
        this.request_tasks_entry(entry);
    });

    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        manager.global_inv_tasks.count(&hash),
        1,
        "an in-flight hash must not be re-requested from its own session"
    );
    assert!(
        rx.try_recv().is_ok(),
        "the remaining available hash must still be requested"
    );
    assert!(rx.try_recv().is_err(), "only the new hash is requested");
    assert!(session.inv_tasks.contains_key(&other));
    assert!(session.available_tasks.is_empty());
}

#[tokio::test]
async fn on_new_tasks_marks_available_only_when_not_in_flight() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let hash = UInt256::from([14u8; 32]);

    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-new-tasks-in-flight"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    {
        let session = &mut manager.sessions.get_mut(&path).expect("session").session;
        session.register_inv_task(hash);
        session.mempool_sent = true;
    }
    // Another session already owns the hash globally.
    assert!(manager.increment_inv_task(hash));

    manager.on_new_tasks(&actor, InvPayload::new(InventoryType::Block, vec![hash]));

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(
        !session.available_tasks.contains(&hash),
        "a hash in flight on this session must not be marked available again"
    );
    assert_eq!(
        manager.global_inv_tasks.count(&hash),
        1,
        "the pending session must not duplicate its own global registration"
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn peer_download_limits_are_consistent() {
    // A full pipeline of answered requests is held in the receive buffer until
    // persistence; a smaller buffer would evict and re-download the tail.
    assert!(
        TaskSession::MAX_RECEIVED_BLOCKS > BLOCK_INDEX_PEER_PIPELINE as usize,
        "the receive buffer must hold a full peer pipeline"
    );
    assert!(BLOCK_INDEX_REQUEST_BATCH <= BLOCK_INDEX_PEER_PIPELINE);
    assert!(BLOCK_INDEX_MIN_REQUEST_RUN <= BLOCK_INDEX_PEER_PIPELINE);
    assert!(
        BLOCK_INDEX_MIN_PIPELINE >= BLOCK_INDEX_MIN_REQUEST_RUN
            && BLOCK_INDEX_MIN_PIPELINE <= BLOCK_INDEX_PEER_PIPELINE,
        "however slowly a peer delivers, a request is worth sending it"
    );
    assert!(
        BLOCK_INDEX_LOOKAHEAD > BLOCK_INDEX_PEER_PIPELINE,
        "the global window must be reachable with a few peers"
    );
}
