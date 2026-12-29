#![allow(unused_imports)]

use super::super::*;
use super::*;
use crate::p2p::RemoteNodeCommand;
use crate::p2p::payloads::{
    InventoryType, extensible_payload::ExtensiblePayload, header::Header, inv_payload::InvPayload,
    transaction::Transaction,
};
use async_trait::async_trait;
use neo_primitives::{UInt160, contains_transaction_type::ContainsTransactionType};
use tokio::sync::mpsc;

#[test]
fn witness_eviction_preserves_requests_and_only_sends_local_cache_events() {
    let mut manager = TaskManager::new();
    manager.attach_system(TestContext::shared());
    let hash = UInt256::from([0x34; 32]);
    let other = UInt256::from([0x35; 32]);
    manager.known_hashes.try_add(hash);
    manager.known_hashes.try_add(other);
    let (first, mut a, _first_relay) = make_peer("first");
    let (second, mut b, _second_relay) = make_peer("second");
    let id = insert_session(&mut manager, &first);
    insert_session(&mut manager, &second);
    manager.with_session_mut(id, |entry, state| {
        assert!(state.increment_inv_task(hash));
        entry.session.register_inv_task(hash);
    });
    manager.handle_command(TaskManagerCommand::ForgetTimedOutTransactionHash { hash });
    assert!(!manager.is_known_hash(&hash));
    assert!(manager.is_known_hash(&other));
    assert_eq!(manager.global_inv_tasks.count(&hash), 1);
    assert!(manager.sessions[&id].session.inv_tasks.contains_key(&hash));
    for rx in [&mut a, &mut b] {
        assert!(matches!(
            rx.try_recv(),
            Ok(RemoteNodeCommand::ForgetTimedOutTransactionHash { hash: h }) if h == hash
        ));
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn on_restart_tasks_skips_re_adding_hash_on_peer_already_tracking_it() {
    let mut manager = TaskManager::new();
    let hash = UInt256::from([0x62u8; 32]);

    let (tx_sender, _rx_sender) = mpsc::channel(8);
    let actor_sender = PeerRef::new(
        crate::p2p::allocate_peer_id(),
        tx_sender,
        mpsc::channel(8).0,
    );
    let path_sender = insert_session(&mut manager, &actor_sender);

    let (tx_other, mut rx_other) = mpsc::channel(8);
    let actor_other = PeerRef::new(crate::p2p::allocate_peer_id(), tx_other, mpsc::channel(8).0);
    let path_other = insert_session(&mut manager, &actor_other);

    manager.with_session_mut(path_sender, |entry, this| {
        assert!(this.increment_inv_task(hash));
        entry.session.register_inv_task(hash);
    });
    manager.with_session_mut(path_other, |entry, this| {
        assert!(this.increment_inv_task(hash));
        entry.session.register_inv_task(hash);
    });
    assert_eq!(manager.global_inv_tasks.count(&hash), 2);

    manager.on_restart_tasks(
        &actor_sender,
        InvPayload::new(InventoryType::Transaction, vec![hash]),
    );

    assert_eq!(manager.global_inv_tasks.count(&hash), 1);
    assert!(
        manager
            .sessions
            .get(&path_other)
            .expect("other")
            .session
            .inv_tasks
            .contains_key(&hash)
    );
    assert!(
        rx_other.try_recv().is_err(),
        "peer already tracking the hash must not be sent a duplicate GetData"
    );
}

#[tokio::test]
async fn broadcast_restart_tasks_clears_all_sessions_before_rescheduling() {
    let mut manager = TaskManager::new();
    let hash = UInt256::from([0x63u8; 32]);
    let stale_time = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(60))
        .unwrap();

    let mut paths = Vec::new();
    let mut receivers = Vec::new();
    for _i in 0..4 {
        let (tx, rx) = mpsc::channel(8);
        let actor = PeerRef::new(crate::p2p::allocate_peer_id(), tx, mpsc::channel(8).0);
        let path = insert_session(&mut manager, &actor);
        manager.with_session_mut(path, |entry, this| {
            entry.session.inv_tasks.insert(hash, stale_time);
            let _ = this.increment_inv_task(hash);
        });
        paths.push(path);
        receivers.push(rx);
    }

    assert_eq!(
        manager.global_inv_tasks.count(&hash),
        crate::p2p::task_manager::MAX_CONCURRENT_TASKS
    );

    manager.broadcast_restart_tasks(InvPayload::new(InventoryType::Transaction, vec![hash]));

    let active_after = paths
        .iter()
        .filter(|path| {
            manager
                .sessions
                .get(*path)
                .expect("session")
                .session
                .inv_tasks
                .get(&hash)
                .is_some_and(|&ts| ts > stale_time)
        })
        .count();
    let stale_remaining = paths
        .iter()
        .filter(|path| {
            manager
                .sessions
                .get(*path)
                .expect("session")
                .session
                .inv_tasks
                .get(&hash)
                .is_some_and(|&ts| ts == stale_time)
        })
        .count();

    assert_eq!(stale_remaining, 0);
    assert_eq!(
        active_after,
        crate::p2p::task_manager::MAX_CONCURRENT_TASKS as usize
    );
    assert_eq!(
        manager.global_inv_tasks.count(&hash),
        crate::p2p::task_manager::MAX_CONCURRENT_TASKS
    );
    let sent_count = receivers
        .iter_mut()
        .filter_map(|rx| rx.try_recv().ok())
        .count();
    assert_eq!(
        sent_count,
        crate::p2p::task_manager::MAX_CONCURRENT_TASKS as usize
    );
}

#[test]
fn unsolicited_and_duplicate_blocks_do_not_cancel_honest_peers() {
    let mut manager = TaskManager::new();
    let (honest_mb, _honest_rx) = mpsc::channel(8);
    let honest = PeerRef::new(
        crate::p2p::allocate_peer_id(),
        honest_mb,
        mpsc::channel(8).0,
    );
    let honest_path = insert_session(&mut manager, &honest);
    manager.with_session_mut(honest_path, |entry, this| {
        entry.session.register_index_task(9);
        assert!(this.increment_index_task(9));
    });

    let (attacker_mb, _attacker_rx) = mpsc::channel(8);
    let attacker = PeerRef::new(
        crate::p2p::allocate_peer_id(),
        attacker_mb,
        mpsc::channel(8).0,
    );
    let attacker_path = insert_session(&mut manager, &attacker);

    let fake_block = block_with_index_and_nonce(9, 999);
    let fake_hash = block_hash(&fake_block);
    manager.complete_inventory(&attacker, fake_hash, Some(Arc::new(fake_block)), Some(9));

    let attacker_session = &manager
        .sessions
        .get(&attacker_path)
        .expect("attacker")
        .session;
    assert!(!attacker_session.received_block.contains_key(&9));
    assert!(!manager.is_known_hash(&fake_hash));

    // Even a duplicate block=None notification from a non-owning peer leaves honest tasks intact.
    manager.complete_inventory(&attacker, fake_hash, None, Some(9));
    let honest_session = &manager.sessions.get(&honest_path).expect("honest").session;
    assert!(honest_session.index_tasks.contains_key(&9));
    assert_eq!(manager.global_index_tasks.count(&9), 1);
    assert!(!manager.is_known_hash(&fake_hash));
}

#[test]
fn request_tasks_entry_respects_max_pending_tasks_when_promoting_available_tasks() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mb, _rx) = mpsc::channel(32);
    let actor = PeerRef::new(crate::p2p::allocate_peer_id(), mb, mpsc::channel(8).0);
    let path = insert_session(&mut manager, &actor);

    manager.with_session_mut(path, |entry, _this| {
        for i in 0..TaskSession::MAX_PENDING_TASKS - 1 {
            let mut b = [0u8; 32];
            b[..4].copy_from_slice(&(i as u32).to_le_bytes());
            b[31] = 0xD0;
            entry.session.register_inv_task(UInt256::from(b));
        }
        for i in 0..10u32 {
            let mut b = [0u8; 32];
            b[..4].copy_from_slice(&i.to_le_bytes());
            b[31] = 0xE0;
            entry.session.available_tasks.insert(UInt256::from(b));
        }
    });

    manager.with_session_mut(path, |entry, this| {
        this.request_tasks_entry(entry);
    });

    let session = &manager.sessions.get(&path).expect("session").session;
    assert_eq!(
        session.inv_tasks.len() + session.index_tasks.len(),
        TaskSession::MAX_PENDING_TASKS
    );
}

#[test]
fn timeout_pruning_clears_received_block_buffer_for_expired_index_tasks() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (mailbox, _rx) = mpsc::channel(16);
    let actor = PeerRef::new(crate::p2p::allocate_peer_id(), mailbox, mpsc::channel(8).0);
    let path = insert_session(&mut manager, &actor);

    manager.task_timeout = Duration::ZERO;
    {
        let entry = manager.sessions.get_mut(&path).expect("session");
        entry.session.register_index_task(12);
        entry
            .session
            .store_received_block(12, UInt256::from([0x12; 32]));
        assert!(entry.session.received_block.contains_key(&12));
    }
    assert!(manager.increment_index_task(12));

    manager.prune_timeouts();

    let session = &manager.sessions.get(&path).expect("session").session;
    assert!(!session.index_tasks.contains_key(&12));
    assert!(
        !session.received_block.contains_key(&12),
        "timed-out index task must release stale received_block entry"
    );
    assert!(!manager.global_index_tasks.is_tracked(&12));
}

#[test]
fn complete_inventory_duplicate_releases_only_reporting_peer() {
    let mut manager = TaskManager::new();
    let hash = UInt256::from([0x22; 32]);
    let mut actors = Vec::new();
    let mut paths = Vec::new();

    for _idx in 0..2 {
        let (mailbox, _rx) = mpsc::channel(8);
        let actor = PeerRef::new(crate::p2p::allocate_peer_id(), mailbox, mpsc::channel(8).0);
        let path = insert_session(&mut manager, &actor);
        let session = &mut manager.sessions.get_mut(&path).expect("session").session;
        session.register_inv_task(hash);
        session.register_index_task(15);
        assert!(manager.increment_inv_task(hash));
        assert!(manager.increment_index_task(15));
        actors.push(actor);
        paths.push(path);
    }

    // Peer 0 drops block 15 via peer-local known_hashes dedup.
    manager.complete_inventory_duplicate(&actors[0], hash, 15);

    let peer0 = &manager.sessions.get(&paths[0]).expect("peer0").session;
    let peer1 = &manager.sessions.get(&paths[1]).expect("peer1").session;
    assert!(!peer0.inv_tasks.contains_key(&hash));
    assert!(!peer0.index_tasks.contains_key(&15));
    assert!(
        peer1.inv_tasks.contains_key(&hash),
        "peer-local dedup must not cancel other peers' inv_tasks"
    );
    assert!(
        peer1.index_tasks.contains_key(&15),
        "peer-local dedup must not cancel other peers' index_tasks"
    );
    assert_eq!(manager.global_inv_tasks.count(&hash), 1);
    assert_eq!(manager.global_index_tasks.count(&15), 1);
}

#[test]
fn unsolicited_none_none_completion_does_not_steal_or_clear_global_inv_task() {
    let mut manager = TaskManager::new();
    let hash = UInt256::from([0x33; 32]);

    let (owner_mailbox, _owner_rx) = mpsc::channel(8);
    let owner = PeerRef::new(
        crate::p2p::allocate_peer_id(),
        owner_mailbox,
        mpsc::channel(8).0,
    );
    let owner_path = insert_session(&mut manager, &owner);
    manager
        .sessions
        .get_mut(&owner_path)
        .expect("owner session")
        .session
        .register_inv_task(hash);
    assert!(manager.increment_inv_task(hash));

    let (unsolicited_mailbox, _unsolicited_rx) = mpsc::channel(8);
    let unsolicited = PeerRef::new(
        crate::p2p::allocate_peer_id(),
        unsolicited_mailbox,
        mpsc::channel(8).0,
    );
    let _unsolicited_path = insert_session(&mut manager, &unsolicited);

    // An unsolicited peer without `hash` in its `inv_tasks` must not clear another peer's task
    // or mark the hash as globally completed.
    manager.complete_inventory(&unsolicited, hash, None, None);
    assert_eq!(manager.global_inv_tasks.count(&hash), 1);
    assert!(!manager.is_known_hash(&hash));

    // Only the peer holding the pending `inv_tasks` entry can complete it.
    manager.complete_inventory(&owner, hash, None, None);
    assert_eq!(manager.global_inv_tasks.count(&hash), 0);
    assert!(manager.is_known_hash(&hash));
}

#[test]
fn release_block_heights_sends_expect_repeat_and_defers_non_frontier() {
    let mut manager = TaskManager::new();
    manager.last_seen_persisted_index = 10;
    let hash = UInt256::from([0x44; 32]);
    let (mailbox, mut rx) = mpsc::channel(8);
    let peer = PeerRef::new(crate::p2p::allocate_peer_id(), mailbox, mpsc::channel(8).0);
    let peer_id = insert_session(&mut manager, &peer);
    {
        let entry = manager.sessions.get_mut(&peer_id).expect("session");
        entry.session.register_index_task(15);
        entry.session.store_received_block(15, hash);
    }
    assert!(manager.increment_index_task(15));

    manager.release_block_heights(&[15]);
    assert!(manager.deferred_block_heights.contains(&15));
    let cmd = rx.try_recv().expect("expect_repeat command");
    assert!(matches!(
        cmd,
        crate::p2p::RemoteNodeCommand::ExpectRepeat { hash: h } if h == hash
    ));

    let mut block = Block::new();
    block.header.set_index(11);
    manager.on_persist_completed(&block);
    assert!(manager.deferred_block_heights.is_empty());
}

#[test]
fn evicted_and_recovered_received_blocks_send_expect_repeat() {
    let mut manager = TaskManager::new();
    manager.last_seen_persisted_index = 10;
    let hash_evict = UInt256::from([0x51; 32]);
    let hash_recover = UInt256::from([0x52; 32]);
    let (mailbox, mut rx) = mpsc::channel(8);
    let peer = PeerRef::new(crate::p2p::allocate_peer_id(), mailbox, mpsc::channel(8).0);
    let peer_id = insert_session(&mut manager, &peer);

    {
        let entry = manager.sessions.get_mut(&peer_id).expect("session");
        entry.session.register_index_task(15);
        entry.session.store_received_block(15, hash_evict);
        entry.session.discard_received_block(15);
    }
    manager.with_session_mut(peer_id, |entry, this| {
        TaskManager::release_evicted_received(&entry.peer, &mut entry.session, this);
    });
    assert!(matches!(
        rx.try_recv(),
        Ok(RemoteNodeCommand::ExpectRepeat { hash }) if hash == hash_evict
    ));

    {
        let entry = manager.sessions.get_mut(&peer_id).expect("session");
        entry.session.register_index_task(11);
        entry.session.store_received_block(11, hash_recover);
    }
    assert!(manager.increment_index_task(11));
    manager.recover_persistence_frontier(11, &[peer_id]);
    assert!(matches!(
        rx.try_recv(),
        Ok(RemoteNodeCommand::ExpectRepeat { hash }) if hash == hash_recover
    ));
}

#[test]
fn known_hashes_cleared_on_drop_and_evict() {
    let mut manager = TaskManager::new();
    manager.last_seen_persisted_index = 10;
    let hash_evict = UInt256::from([0x71; 32]);
    let hash_recover = UInt256::from([0x72; 32]);
    let (mailbox, _rx) = mpsc::channel(8);
    let peer = PeerRef::new(crate::p2p::allocate_peer_id(), mailbox, mpsc::channel(8).0);
    let peer_id = insert_session(&mut manager, &peer);

    manager.known_hashes.try_add(hash_evict);
    manager.known_hashes.try_add(hash_recover);
    {
        let entry = manager.sessions.get_mut(&peer_id).expect("session");
        entry.session.register_index_task(15);
        entry.session.store_received_block(15, hash_evict);
        entry.session.discard_received_block(15);
    }
    let mut dropped = Vec::new();
    manager.with_session_mut(peer_id, |entry, this| {
        dropped = TaskManager::release_evicted_received(&entry.peer, &mut entry.session, this);
    });
    manager.forget_unheld_hashes(&dropped);
    assert!(!manager.is_known_hash(&hash_evict));

    {
        let entry = manager.sessions.get_mut(&peer_id).expect("session");
        entry.session.register_index_task(11);
        entry.session.store_received_block(11, hash_recover);
    }
    assert!(manager.increment_index_task(11));
    manager.recover_persistence_frontier(11, &[peer_id]);
    assert!(!manager.is_known_hash(&hash_recover));
}

#[test]
fn rejected_duplicate_overflow_and_disconnect_do_not_poison_known_hashes() {
    let mut manager = TaskManager::new();
    manager.last_seen_persisted_index = 10;
    let (m_tx, mut m_rx) = mpsc::channel(8);
    let malicious = PeerRef::new(crate::p2p::allocate_peer_id(), m_tx, mpsc::channel(8).0);
    let m_id = insert_session(&mut manager, &malicious);
    let (h_tx, _h_rx) = mpsc::channel(8);
    let honest = PeerRef::new(crate::p2p::allocate_peer_id(), h_tx, mpsc::channel(8).0);
    let h_id = insert_session(&mut manager, &honest);

    // 1. Conflicting block (Disconnect) must not poison known_hashes or strip honest available_tasks.
    let mut fake = Block::new();
    fake.header.set_index(12);
    fake.header.set_nonce(1);
    let fake_hash = fake.hash();
    let mut real = Block::new();
    real.header.set_index(12);
    real.header.set_nonce(2);
    let real_hash = real.hash();
    {
        let entry = manager.sessions.get_mut(&m_id).unwrap();
        entry.session.register_index_task(12);
        entry.session.store_received_block(12, fake_hash);
    }
    manager
        .sessions
        .get_mut(&h_id)
        .unwrap()
        .session
        .available_tasks
        .insert(real_hash);
    manager.complete_inventory(&malicious, real_hash, Some(Arc::new(real)), Some(12));
    assert!(!manager.is_known_hash(&real_hash));
    assert!(
        manager.sessions[&h_id]
            .session
            .available_tasks
            .contains(&real_hash)
    );

    // 2. Duplicate completion (block = None, allow_empty_block_supply = false) must not re-poison.
    let dup_hash = UInt256::from([0x81; 32]);
    manager
        .sessions
        .get_mut(&m_id)
        .unwrap()
        .session
        .register_inv_task(dup_hash);
    manager.increment_inv_task(dup_hash);
    manager
        .sessions
        .get_mut(&h_id)
        .unwrap()
        .session
        .available_tasks
        .insert(dup_hash);
    manager.complete_inventory_duplicate(&malicious, dup_hash, 12);
    assert!(!manager.is_known_hash(&dup_hash));
    assert!(
        manager.sessions[&h_id]
            .session
            .available_tasks
            .contains(&dup_hash)
    );

    // 3. Receive buffer overflow sends ExpectRepeat and does not poison known_hashes.
    let fill_limit =
        u32::try_from(crate::p2p::sessions::task_session::TaskSession::MAX_RECEIVED_BLOCKS)
            .expect("MAX_RECEIVED_BLOCKS fits in u32");
    {
        let entry = manager.sessions.get_mut(&m_id).unwrap();
        for offset in 0..fill_limit {
            entry
                .session
                .store_received_block(100 + offset, UInt256::from([0x40; 32]));
        }
        entry.session.register_index_task(100 + fill_limit);
    }
    let mut overflow_block = Block::new();
    overflow_block.header.set_index(100 + fill_limit);
    overflow_block.header.set_nonce(9);
    let overflow_hash = overflow_block.hash();
    manager.complete_inventory(
        &malicious,
        overflow_hash,
        Some(Arc::new(overflow_block)),
        Some(100 + fill_limit),
    );
    assert!(!manager.is_known_hash(&overflow_hash));
    let mut saw_repeat = false;
    while let Ok(cmd) = m_rx.try_recv() {
        if matches!(cmd, RemoteNodeCommand::ExpectRepeat { hash } if hash == overflow_hash) {
            saw_repeat = true;
        }
    }
    assert!(saw_repeat, "overflow must send ExpectRepeat");

    // 4. Disconnecting sole holder of unpersisted received block clears known_hashes.
    let sole_hash = UInt256::from([0x99; 32]);
    manager.known_hashes.try_add(sole_hash);
    manager
        .sessions
        .get_mut(&h_id)
        .unwrap()
        .session
        .received_block
        .insert(50, sole_hash);
    manager.remove_session_by_id(h_id);
    assert!(!manager.is_known_hash(&sole_hash));
}
