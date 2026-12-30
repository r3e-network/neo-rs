#![allow(dead_code, unused_imports)]

use super::*;
use crate::p2p::payloads::{
    InventoryType, extensible_payload::ExtensiblePayload, header::Header, inv_payload::InvPayload,
    transaction::Transaction,
};
use crate::p2p::ports::{PersistCompleted, PersistFailed, RelayOutcome, RelayReply};
use async_trait::async_trait;
use neo_primitives::{UInt160, contains_transaction_type::ContainsTransactionType};
use tokio::sync::{broadcast, mpsc};

mod part_1;
mod part_2;
mod part_3;
mod part_4;

pub(super) fn make_peer(
    name: &str,
) -> (
    PeerRef,
    mpsc::Receiver<crate::p2p::RemoteNodeCommand>,
    mpsc::Receiver<RelayOutcome>,
) {
    let _ = name;
    let (tx, rx) = mpsc::channel(32);
    let (relay_tx, relay_rx) = mpsc::channel(32);
    (
        PeerRef::new(crate::p2p::allocate_peer_id(), tx, relay_tx),
        rx,
        relay_rx,
    )
}

pub(super) fn insert_session(manager: &mut TaskManager, peer: &PeerRef) -> PeerId {
    let peer_id = peer.id();
    manager.sessions.insert(
        peer_id,
        SessionEntry {
            peer: peer.clone(),
            session: TaskSession::new(&VersionPayload::default()),
        },
    );
    peer_id
}

/// An otherwise default block identified by `index` and `nonce`.
pub(super) fn block_with_index_and_nonce(index: u32, nonce: u64) -> Block {
    let mut block = Block::new();
    block.header.set_index(index);
    block.header.set_nonce(nonce);
    block
}

pub(super) fn block_hash(block: &Block) -> UInt256 {
    let clone = block.clone();
    clone.try_hash().expect("block hash")
}

/// One request round for `peer_id`; whether it sent a block request.
pub(super) fn request_round(manager: &mut TaskManager, peer_id: PeerId) -> bool {
    let before = manager.tick.requests;
    manager.with_session_mut(peer_id, |entry, this| this.request_tasks_entry(entry));
    manager.tick.requests != before
}

/// Fills the pipelines of `peer_ids` the way a live sync does: the peers get a
/// request round in turn, and the first block of every request arrives before
/// the next round, which releases the peer's next request.
pub(super) fn fill_pipelines(manager: &mut TaskManager, peer_ids: &[PeerId]) {
    loop {
        let mut sent = false;
        for &peer_id in peer_ids {
            manager.with_session_mut(peer_id, |entry, _| {
                if let Some((start, _)) = entry.session.pending_index_request() {
                    entry.session.note_block_arrived(start);
                }
            });
            sent |= request_round(manager, peer_id);
        }
        if !sent {
            return;
        }
    }
}

pub(super) fn fill_pipeline(manager: &mut TaskManager, peer_id: PeerId) {
    fill_pipelines(manager, &[peer_id]);
}

/// Minimal in-memory `P2PContext` for scheduling tests.
pub(super) struct TestContext;

impl std::fmt::Debug for TestContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestContext").finish_non_exhaustive()
    }
}

impl TestContext {
    pub(super) fn shared() -> Arc<dyn P2PContext> {
        Arc::new(Self)
    }
}

#[async_trait]
impl P2PContext for TestContext {
    fn highest_header_index(&self) -> u32 {
        0
    }

    fn header_tip_index(&self) -> Option<u32> {
        None
    }

    fn contains_block(&self, _hash: &UInt256) -> bool {
        false
    }

    fn contains_ledger_transaction(&self, _hash: &UInt256) -> bool {
        false
    }

    fn subscribe_persist_completed(&self) -> broadcast::Receiver<PersistCompleted> {
        unimplemented!("not exercised by scheduling tests")
    }

    fn subscribe_persist_failed(&self) -> broadcast::Receiver<PersistFailed> {
        unimplemented!("not exercised by scheduling tests")
    }

    async fn submit_inventory_block(
        &self,
        _block: Arc<Block>,
        _relay: bool,
        _sender_id: Option<u64>,
        _reply: Option<RelayReply>,
    ) -> Result<(), String> {
        unimplemented!("not exercised by scheduling tests")
    }

    async fn submit_inventory_extensible(
        &self,
        _payload: ExtensiblePayload,
        _relay: bool,
        _reply: Option<RelayReply>,
    ) -> Result<(), String> {
        unimplemented!("not exercised by scheduling tests")
    }

    async fn submit_headers(
        &self,
        _headers: Vec<Header>,
        _peer: Option<PeerRef>,
    ) -> Result<(), String> {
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
        0
    }

    fn try_get_block(&self, _hash: &UInt256) -> Option<Block> {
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
        _reply: Option<RelayReply>,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// Two peers that can both serve height 9. The first has been waiting for
/// it on its only request for `waited`; the receivers are returned so the
/// peer mailboxes stay open.
pub(super) fn frontier_sources(
    manager: &mut TaskManager,
    waited: Duration,
) -> (PeerId, PeerId, Vec<Box<dyn std::any::Any>>) {
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now();

    let mut peer_ids = Vec::new();
    let mut receivers: Vec<Box<dyn std::any::Any>> = Vec::new();
    for name in ["peer-slow-frontier", "peer-second-source"] {
        let (peer, rx, relay_rx) = make_peer(name);
        receivers.push(Box::new((rx, relay_rx)));
        let peer_id = insert_session(manager, &peer);
        manager
            .sessions
            .get_mut(&peer_id)
            .expect("session")
            .session
            .last_block_index = 20;
        peer_ids.push(peer_id);
    }
    let slow = &mut manager
        .sessions
        .get_mut(&peer_ids[0])
        .expect("slow session")
        .session;
    slow.register_index_task(9);
    slow.index_tasks
        .insert(9, std::time::Instant::now().checked_sub(waited).unwrap());
    assert!(manager.increment_index_task(9));
    (peer_ids[0], peer_ids[1], receivers)
}

/// Two peers at height `peer_height`; the first is asked for `requested`
/// heights `waited` ago, the second has nothing in flight. Persisted height is
/// 8, so height 9 is the frontier. The receivers are returned so the peer
/// mailboxes stay open.
pub(super) fn stalled_run_sources(
    manager: &mut TaskManager,
    requested: std::ops::Range<u32>,
    waited: Duration,
    peer_height: u32,
) -> (PeerId, PeerId, Vec<Box<dyn std::any::Any>>) {
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 8;
    manager.last_persisted_at = std::time::Instant::now();

    let mut peer_ids = Vec::new();
    let mut receivers: Vec<Box<dyn std::any::Any>> = Vec::new();
    for name in ["peer-stalled-run", "peer-second-run-source"] {
        let (peer, rx, relay_rx) = make_peer(name);
        receivers.push(Box::new((rx, relay_rx)));
        let peer_id = insert_session(manager, &peer);
        manager.with_session_mut(peer_id, |entry, _this| {
            entry.session.last_block_index = peer_height;
        });
        peer_ids.push(peer_id);
    }

    let requested_at = std::time::Instant::now().checked_sub(waited).unwrap();
    manager.with_session_mut(peer_ids[0], |entry, this| {
        for height in requested.clone() {
            entry.session.index_tasks.insert(height, requested_at);
            assert!(this.increment_index_task(height));
        }
    });
    (peer_ids[0], peer_ids[1], receivers)
}

#[test]
fn pipeline_full_clamps_scan_to_peer_height() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    manager.last_seen_persisted_index = 1000;
    let (peer, mut rx, _relay_rx) = make_peer("lagging");
    let peer_id = insert_session(&mut manager, &peer);
    manager.with_session_mut(peer_id, |entry, this| {
        entry.session.last_block_index = 1005;
        // Fill peer's index_tasks up to BLOCK_INDEX_PEER_PIPELINE so pipeline_full is true.
        for h in 900..900 + BLOCK_INDEX_PEER_PIPELINE {
            entry.session.register_index_task(h);
        }
        this.request_tasks_entry(entry);
    });
    let mut saw_req = false;
    while let Ok(cmd) = rx.try_recv() {
        if let crate::p2p::RemoteNodeCommand::Send(msg) = cmd
            && let crate::p2p::ProtocolMessage::GetBlockByIndex(req) = msg.payload
        {
            saw_req = true;
            let end = req.index_start.saturating_add(req.count.max(0) as u32) - 1;
            assert!(
                end <= 1005,
                "requested past peer last_block_index: start={}, count={}",
                req.index_start,
                req.count
            );
        }
    }
    assert!(saw_req, "expected frontier GetBlockByIndex request");
}

#[test]
fn complete_inventory_clears_completing_session_available_tasks() {
    let mut manager = TaskManager::new();
    manager.system = Some(TestContext::shared());
    let (peer, _rx, _relay_rx) = make_peer("deliverer");
    let peer_id = insert_session(&mut manager, &peer);
    let block = block_with_index_and_nonce(1, 7);
    let hash = block_hash(&block);
    manager.with_session_mut(peer_id, |entry, _| {
        entry.session.available_tasks.insert(hash);
        entry.session.register_index_task(1);
    });
    assert!(manager.increment_index_task(1));
    manager.complete_inventory(&peer, hash, Some(Arc::new(block)), Some(1));
    let remaining = manager
        .sessions
        .get(&peer_id)
        .unwrap()
        .session
        .available_tasks
        .contains(&hash);
    assert!(!remaining);
}
