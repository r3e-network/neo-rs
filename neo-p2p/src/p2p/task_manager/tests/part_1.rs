#![allow(unused_imports)]

use super::super::*;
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

    let path = insert_session(&mut manager, &actor);
    manager.complete_inventory(&actor, HEADER_TASK_HASH, None, None);
    assert!(!manager.is_known_hash(&HEADER_TASK_HASH));

    manager
        .sessions
        .get_mut(&path)
        .expect("registered session")
        .session
        .inv_tasks
        .insert(block_hash, std::time::Instant::now());
    manager.complete_inventory(&actor, block_hash, None, None);
    assert!(manager.is_known_hash(&block_hash));
}

#[test]
fn unknown_session_cannot_poison_known_hashes_or_cancel_tasks() {
    let mut manager = TaskManager::new();
    let (auth_tx, _auth_rx) = mpsc::channel(8);
    let auth_actor = ActorRef::new(
        ActorPath::root("test", "peer-authorized"),
        auth_tx,
        Weak::new(),
    );
    let (rogue_tx, _rogue_rx) = mpsc::channel(8);
    let rogue_actor = ActorRef::new(
        ActorPath::root("test", "peer-unregistered"),
        rogue_tx,
        Weak::new(),
    );
    let block_hash = UInt256::from([0x7a; 32]);

    let auth_path = insert_session(&mut manager, &auth_actor);
    manager
        .sessions
        .get_mut(&auth_path)
        .expect("registered session")
        .session
        .available_tasks
        .insert(block_hash);

    manager.complete_inventory(&rogue_actor, block_hash, None, None);
    assert!(
        !manager.is_known_hash(&block_hash),
        "unknown actor must not inject known hashes"
    );
    assert!(
        manager
            .sessions
            .get(&auth_path)
            .expect("registered session")
            .session
            .available_tasks
            .contains(&block_hash),
        "unknown actor must not remove active tasks from registered sessions"
    );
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

    // The reporting peer never owned the hash, so its NotFound must not steal
    // the owner's global task count or cause us to re-request the hash from
    // the peer that just reported NotFound.
    manager.on_restart_tasks(&reporter, InvPayload::new(InventoryType::Block, vec![hash]));

    assert_eq!(manager.global_inv_tasks.count(&hash), 1);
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
    assert!(!reporter_session.inv_tasks.contains_key(&hash));
    assert!(reporter_rx.try_recv().is_err());

    // A repeat NotFound from the non-owner continues to preserve the owner's count.
    manager.on_restart_tasks(&reporter, InvPayload::new(InventoryType::Block, vec![hash]));
    assert_eq!(manager.global_inv_tasks.count(&hash), 1);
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
        .store_received_block(7, block_hash(&existing));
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
    session.store_received_block(9, block_hash(&block));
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
    session.update_last_block_index(9);
    session.store_received_block(9, block_hash(&block_with_index_and_nonce(9, 1)));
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
fn stalled_frontier_skips_peer_behind_frontier() {
    let mut manager = TaskManager::new();
    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-behind-frontier"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now()
        .checked_sub(manager.task_timeout + Duration::from_secs(1))
        .unwrap();
    let session = &mut manager.sessions.get_mut(&path).expect("session").session;
    session.update_last_block_index(5);

    manager.prune_timeouts();

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(!session.index_tasks.contains_key(&9));
    assert!(rx.try_recv().is_err());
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
        session.store_received_block(9, block_hash(&block_with_index_and_nonce(9, number)));
        session.store_received_block(10, block_hash(&block_with_index_and_nonce(10, number)));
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
    manager.answer_timeout = Duration::from_secs(5);
    manager.with_session_mut(&path, |entry, _| {
        entry
            .session
            .age_unanswered_requests(Duration::from_secs(10));
    });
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
            .store_received_block(43, block_hash(&block_with_index_and_nonce(43, 1)));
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
            .store_received_block(1, block_hash(&block_with_index_and_nonce(1, 1)));
    });
    assert!(
        request_round(&mut manager, &path),
        "any block the peer delivers ends the pause"
    );
    assert!(manager.global_index_tasks.is_tracked(&1));
}

#[test]
fn peer_going_silent_after_first_block_times_out_and_releases_queued_requests() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(16);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-silent-after-first-block"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager.with_session_mut(&path, |entry, _| {
        entry.session.last_block_index = 100_000;
    });
    assert!(request_round(&mut manager, &path));
    assert!(request_round(&mut manager, &path));

    // Deliver the first request's blocks so `last_block_received` is newer
    // than the queued second request's `sent_at`, then simulate the peer going silent.
    for index in [1, BLOCK_INDEX_REQUEST_BATCH] {
        let block = block_with_index_and_nonce(index, index as u64);
        manager.complete_inventory(&actor, block_hash(&block), Some(block), Some(index));
    }
    manager.answer_timeout = Duration::from_secs(5);
    manager.with_session_mut(&path, |entry, _| {
        entry
            .session
            .age_unanswered_requests(Duration::from_secs(10));
        entry
            .session
            .age_last_block_received(Duration::from_secs(10));
    });
    manager.prune_timeouts();

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(!session.has_unanswered_request());
    assert!(session.is_unresponsive());
    assert!(session.block_task_timeouts >= 1);
}

#[test]
fn persist_and_index_timeout_prune_obsolete_unanswered_requests() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(16);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-prune-unanswered"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);
    manager.with_session_mut(&path, |entry, _| {
        entry.session.last_block_index = 100_000;
    });
    assert!(request_round(&mut manager, &path));
    assert!(
        manager
            .sessions
            .get(&path)
            .expect("session")
            .session
            .has_unanswered_request()
    );

    // Non-sequential jump persist across the whole queued batch clears its
    // `unanswered_requests` entry (cap `last_block_index` first so `on_persist_completed`
    // doesn't immediately enqueue a follow-up request for height 51+).
    manager.with_session_mut(&path, |entry, _| {
        entry.session.last_block_index = BLOCK_INDEX_REQUEST_BATCH;
    });
    let jump_block = block_with_index_and_nonce(BLOCK_INDEX_REQUEST_BATCH, 99);
    manager.on_persist_completed(&jump_block);
    assert!(
        !manager
            .sessions
            .get(&path)
            .expect("session")
            .session
            .has_unanswered_request()
    );

    // An index-task timeout on another queued request also clears `unanswered_requests`.
    manager.with_session_mut(&path, |entry, _| {
        entry.session.note_index_request(201, 2);
        entry
            .session
            .index_tasks
            .insert(201, std::time::Instant::now() - Duration::from_secs(60));
        entry
            .session
            .index_tasks
            .insert(202, std::time::Instant::now() - Duration::from_secs(60));
        let expired = entry
            .session
            .prune_timed_out_index_tasks(Duration::from_secs(10));
        assert_eq!(expired.len(), 2);
        assert!(!entry.session.has_unanswered_request());
    });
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
