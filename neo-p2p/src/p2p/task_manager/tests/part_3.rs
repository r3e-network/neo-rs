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
            .store_received_block(9, block_hash(&block_with_index_and_nonce(9, 1)));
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
        .store_received_block(9, block_hash(&stored));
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

#[tokio::test]
async fn on_restart_tasks_routes_not_found_to_other_session_without_re_asking_sender() {
    let mut manager = TaskManager::new();
    let owned_hash = UInt256::from([21u8; 32]);
    let foreign_hash = UInt256::from([22u8; 32]);

    let (tx_sender, mut rx_sender) = mpsc::channel(8);
    let actor_sender = ActorRef::new(
        ActorPath::root("test", "peer-notfound-sender"),
        tx_sender,
        Weak::new(),
    );
    let path_sender = insert_session(&mut manager, &actor_sender);

    let (tx_other, mut rx_other) = mpsc::channel(8);
    let actor_other = ActorRef::new(
        ActorPath::root("test", "peer-notfound-other"),
        tx_other,
        Weak::new(),
    );
    let path_other = insert_session(&mut manager, &actor_other);

    manager
        .sessions
        .get_mut(&path_sender)
        .expect("sender")
        .session
        .register_inv_task(owned_hash);
    assert!(manager.increment_inv_task(owned_hash));

    manager
        .sessions
        .get_mut(&path_other)
        .expect("other")
        .session
        .register_inv_task(foreign_hash);
    assert!(manager.increment_inv_task(foreign_hash));

    manager.on_restart_tasks(
        &actor_sender,
        InvPayload::new(InventoryType::Transaction, vec![owned_hash, foreign_hash]),
    );

    assert_eq!(
        manager.global_inv_tasks.count(&foreign_hash),
        1,
        "NotFound from sender must not steal another session's tracked hash"
    );
    assert_eq!(
        manager.global_inv_tasks.count(&owned_hash),
        1,
        "owned hash should be re-assigned to the other session"
    );
    assert!(
        !manager
            .sessions
            .get(&path_sender)
            .expect("sender")
            .session
            .inv_tasks
            .contains_key(&owned_hash),
        "sender session must not be re-assigned the hash it reported NotFound"
    );
    assert!(
        manager
            .sessions
            .get(&path_other)
            .expect("other")
            .session
            .inv_tasks
            .contains_key(&owned_hash),
        "other session should pick up the NotFound hash"
    );
    assert!(
        rx_sender.try_recv().is_err(),
        "must not re-send GetData for NotFound back to sender"
    );
    assert!(
        rx_other.try_recv().is_ok(),
        "other session must receive GetData for the owned hash"
    );
}

#[tokio::test]
async fn schedule_inv_requests_and_on_new_tasks_respect_max_pending_tasks() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-max-pending"),
        mailbox,
        Weak::new(),
    );
    let path = insert_session(&mut manager, &actor);

    // Saturate inv_tasks at MAX_PENDING_TASKS so request_tasks_entry returns early,
    // fill available_tasks to MAX_PENDING_TASKS - 1, and verify on_new_tasks caps at MAX_PENDING_TASKS.
    for i in 0..TaskSession::MAX_PENDING_TASKS {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&(i as u32).to_le_bytes());
        bytes[31] = 0xAA;
        let session = &mut manager.sessions.get_mut(&path).expect("session").session;
        session.register_inv_task(UInt256::from(bytes));
        if i < TaskSession::MAX_PENDING_TASKS - 1 {
            bytes[31] = 0xAC;
            session.available_tasks.insert(UInt256::from(bytes));
        }
    }

    let h1 = UInt256::from([0x71u8; 32]);
    let h2 = UInt256::from([0x72u8; 32]);
    assert!(manager.increment_inv_task(h1));
    assert!(manager.increment_inv_task(h2));

    manager.on_new_tasks(&actor, InvPayload::new(InventoryType::Block, vec![h1, h2]));
    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        session.available_tasks.len(),
        TaskSession::MAX_PENDING_TASKS
    );
    assert!(session.available_tasks.contains(&h1));
    assert!(!session.available_tasks.contains(&h2));

    // Now fill inv_tasks to MAX_PENDING_TASKS - 1 and verify schedule_inv_requests stops at the cap.
    let (mailbox2, mut rx2) = mpsc::channel(8);
    let actor2 = ActorRef::new(
        ActorPath::root("test", "peer-max-inv"),
        mailbox2,
        Weak::new(),
    );
    let path2 = insert_session(&mut manager, &actor2);
    for i in 0..(TaskSession::MAX_PENDING_TASKS - 1) {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&(i as u32).to_le_bytes());
        bytes[31] = 0xBB;
        manager
            .sessions
            .get_mut(&path2)
            .expect("session2")
            .session
            .register_inv_task(UInt256::from(bytes));
    }

    let c1 = UInt256::from([0x81u8; 32]);
    let c2 = UInt256::from([0x82u8; 32]);
    let mut scheduled = false;
    manager.with_session_mut(&path2, |entry, this| {
        scheduled = this.schedule_inv_requests(
            entry,
            &actor2,
            &[c1, c2],
            InventoryType::Transaction,
            "cap test",
        );
    });
    assert!(scheduled);
    let session2 = &manager.sessions.get(&path2).expect("session2").session;
    assert_eq!(session2.inv_tasks.len(), TaskSession::MAX_PENDING_TASKS);
    assert!(session2.inv_tasks.contains_key(&c1));
    assert!(!session2.inv_tasks.contains_key(&c2));
    assert!(!manager.global_inv_tasks.is_tracked(&c2));
    assert!(rx2.try_recv().is_ok());
}

#[test]
fn frontier_hedge_does_not_starve_earlier_heights_when_peer_skips_or_fails() {
    // Case 1: first peer in hedge_order skips 9..13 (already has them) and claims 13..17;
    // the second peer must still claim 9..13 rather than having a monotonic cursor skip them.
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now();
    manager.task_timeout = std::time::Duration::from_secs(60);

    let (slow_mb, _slow_rx) = mpsc::channel(16);
    let slow_actor = ActorRef::new(ActorPath::root("test", "peer-slow"), slow_mb, Weak::new());
    let slow_path = insert_session(&mut manager, &slow_actor);

    let (mid_mb, mut mid_rx) = mpsc::channel(16);
    let mid_actor = ActorRef::new(ActorPath::root("test", "peer-mid"), mid_mb, Weak::new());
    let mid_path = insert_session(&mut manager, &mid_actor);

    let (spare_mb, mut spare_rx) = mpsc::channel(16);
    let spare_actor = ActorRef::new(ActorPath::root("test", "peer-spare"), spare_mb, Weak::new());
    let spare_path = insert_session(&mut manager, &spare_actor);

    let stalled_at = std::time::Instant::now()
        .checked_sub(FRONTIER_EXTRA_SOURCE_DELAY)
        .unwrap();
    manager.with_session_mut(&slow_path, |entry, this| {
        entry.session.last_block_index = 20;
        for height in 9..17 {
            entry.session.index_tasks.insert(height, stalled_at);
            assert!(this.increment_index_task(height));
        }
    });
    manager.with_session_mut(&mid_path, |entry, this| {
        entry.session.last_block_index = 20;
        for height in 9..13 {
            entry.session.index_tasks.insert(height, stalled_at);
            assert!(this.increment_index_task(height));
        }
    });
    manager.with_session_mut(&spare_path, |entry, _this| {
        entry.session.last_block_index = 20;
        // More owed heights puts `spare` after `mid` in `hedge_order`.
        for height in 100..110 {
            entry.session.register_index_task(height);
        }
    });

    manager.prune_timeouts();

    let mid = &manager.sessions.get(&mid_path).expect("mid").session;
    let spare = &manager.sessions.get(&spare_path).expect("spare").session;
    assert!(
        (13..17).all(|h| mid.index_tasks.contains_key(&h)),
        "first peer should claim 13..17"
    );
    assert!(
        (9..13).all(|h| spare.index_tasks.contains_key(&h)),
        "second peer must not be starved of earlier unclaimed heights 9..13"
    );
    assert!(mid_rx.try_recv().is_ok());
    assert!(spare_rx.try_recv().is_ok());

    // Case 2: if sending to the first peer fails, the next peer still claims the range.
    let mut manager2 = TaskManager::new();
    manager2.system = Some(TestContext::shared());
    manager2.last_seen_persisted_index = 8;
    manager2.last_persisted_at = std::time::Instant::now();
    manager2.task_timeout = std::time::Duration::from_secs(60);

    let (slow2_mb, _slow2_rx) = mpsc::channel(16);
    let slow2_actor = ActorRef::new(ActorPath::root("test", "peer-slow2"), slow2_mb, Weak::new());
    let slow2_path = insert_session(&mut manager2, &slow2_actor);

    let (dead_mb, dead_rx) = mpsc::channel(16);
    drop(dead_rx);
    let dead_actor = ActorRef::new(ActorPath::root("test", "peer-dead"), dead_mb, Weak::new());
    let dead_path = insert_session(&mut manager2, &dead_actor);

    let (ok_mb, mut ok_rx) = mpsc::channel(16);
    let ok_actor = ActorRef::new(ActorPath::root("test", "peer-ok"), ok_mb, Weak::new());
    let ok_path = insert_session(&mut manager2, &ok_actor);

    let delayed_at = std::time::Instant::now()
        .checked_sub(FRONTIER_REDUNDANT_DELAY)
        .unwrap();
    manager2.with_session_mut(&slow2_path, |entry, this| {
        entry.session.last_block_index = 20;
        for height in 9..13 {
            entry.session.index_tasks.insert(height, delayed_at);
            assert!(this.increment_index_task(height));
        }
    });
    manager2.with_session_mut(&dead_path, |entry, _this| {
        entry.session.last_block_index = 20;
    });
    manager2.with_session_mut(&ok_path, |entry, _this| {
        entry.session.last_block_index = 20;
        entry.session.block_task_timeouts = 2;
    });

    manager2.prune_timeouts();

    let dead = &manager2.sessions.get(&dead_path).expect("dead").session;
    let ok = &manager2.sessions.get(&ok_path).expect("ok").session;
    assert!(dead.index_tasks.is_empty());
    assert!(
        (9..11).all(|h| ok.index_tasks.contains_key(&h)),
        "healthy fallback peer must reclaim the frontier heights abandoned by the failed send"
    );
    assert!(ok_rx.try_recv().is_ok());
}

#[tokio::test]
async fn on_new_tasks_deduplicates_duplicate_hashes_so_not_found_clears_global_count() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, mut rx) = mpsc::channel(8);
    let actor = ActorRef::new(
        ActorPath::root("test", "peer-dup-inv"),
        mailbox,
        Weak::new(),
    );
    let _path = insert_session(&mut manager, &actor);

    let hash = UInt256::from([0x61u8; 32]);
    manager.on_new_tasks(
        &actor,
        InvPayload::new(InventoryType::Transaction, vec![hash, hash, hash]),
    );

    assert_eq!(manager.global_inv_tasks.count(&hash), 1);
    assert!(rx.try_recv().is_ok());

    manager.on_restart_tasks(
        &actor,
        InvPayload::new(InventoryType::Transaction, vec![hash]),
    );

    assert!(
        !manager.global_inv_tasks.is_tracked(&hash),
        "single NotFound from the owning peer must clear all global tracking after deduplication"
    );
}
