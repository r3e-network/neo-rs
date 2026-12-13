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
    slow.store_received_block(9, block_hash(&block_with_index_and_nonce(9, 1)));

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
        slow.store_received_block(10, block_hash(&block_with_index_and_nonce(10, 1)));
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
    manager
        .sessions
        .get_mut(&late_path)
        .expect("session")
        .session
        .record_timed_out_height(9);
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
