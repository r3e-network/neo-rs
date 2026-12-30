use super::block_validation::{
    IncomingBlockDisconnect, IncomingBlockOutcome, PersistedBlockMatch, match_persisted_block,
    persisted_block_hash, validate_incoming_block,
};
use super::peer_commands::disconnect as disconnect_peer;
use super::{HEADER_TASK_HASH, TaskManager};
use crate::p2p::{PeerFault, PeerRef, payloads::block::Block};
use neo_primitives::UInt256;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{trace, warn};

fn note_received_block_drop(
    peer: &PeerRef,
    block_index: u32,
    retained_blocks: usize,
    retained_bytes: usize,
) {
    static DROPPED: AtomicU64 = AtomicU64::new(0);
    let dropped = DROPPED.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    if dropped & 1023 != 1 {
        return;
    }
    warn!(
        target: "neo",
        peer = %peer.id(),
        block_index,
        retained_blocks,
        retained_bytes,
        dropped,
        "dropping blocks: per-peer received-block budget exceeded"
    );
}

impl TaskManager {
    fn record_known_hash(&mut self, hash: UInt256) {
        self.known_hashes.try_add(hash);
    }

    pub(super) fn complete_inventory(
        &mut self,
        peer: &PeerRef,
        hash: UInt256,
        block: Option<Arc<Block>>,
        block_index: Option<u32>,
    ) {
        self.complete_inventory_inner(peer, hash, block, block_index, true);
    }

    /// Releases only the completing session's task for `block_index` after
    /// peer-local `known_hashes` deduplication without cancelling other peers'
    /// requests for the height.
    pub(super) fn complete_inventory_duplicate(
        &mut self,
        peer: &PeerRef,
        hash: UInt256,
        block_index: u32,
    ) {
        self.complete_inventory_inner(peer, hash, None, Some(block_index), false);
    }

    fn complete_inventory_inner(
        &mut self,
        peer: &PeerRef,
        hash: UInt256,
        block: Option<Arc<Block>>,
        block_index: Option<u32>,
        allow_empty_block_supply: bool,
    ) {
        let peer_id = peer.id();
        let index = block.as_deref().map(Block::index).or(block_index);

        trace!(
            target: "neo",
            peer = %peer_id,
            hash = %hash,
            block_index = ?block_index,
            has_block = block.is_some(),
            allow_empty_block_supply,
            "inventory completed"
        );

        let Some(mut entry) = self.sessions.remove(&peer_id) else {
            trace!(target: "neo", peer = %peer_id, "inventory completion for unknown session");
            return;
        };

        let peer_ref = entry.peer.clone();

        let authorized = if let Some(payload) = block.as_ref() {
            let payload_index = payload.index();
            entry.session.was_height_requested(payload_index)
                || entry.session.inv_tasks.contains_key(&hash)
        } else if let Some(idx) = block_index {
            hash == HEADER_TASK_HASH
                || entry.session.inv_tasks.contains_key(&hash)
                || entry.session.was_height_requested(idx)
        } else {
            hash == HEADER_TASK_HASH || entry.session.inv_tasks.contains_key(&hash)
        };
        if !authorized {
            trace!(
                target: "neo",
                peer = %peer_ref.id(),
                block_index = ?index,
                hash = %hash,
                "dropping unsolicited inventory completion"
            );
            self.sessions.insert(peer_id, entry);
            return;
        }

        // Any copy the peer sends proves that it has taken its last block
        // request out of its mailbox, so the next one may be sent.
        match (&block, block_index) {
            (Some(payload), _) => entry.session.note_block_arrived(payload.index()),
            (None, Some(index)) => entry.session.note_block_arrived(index),
            (None, None) => {}
        }

        // The completing session's own entries end here. The entries of the
        // other sessions are released below, and only when this completion
        // actually supplies the height.
        let completed_inv = entry.session.complete_inv_task(&hash);

        if let Some(requested_at) =
            index.and_then(|index| entry.session.complete_index_task_at(index))
        {
            let latency = requested_at.elapsed();
            self.tick.latency_sum += latency;
            self.tick.latency_count += 1;
            self.tick.latency_max = self.tick.latency_max.max(latency);
        }
        if let Some(index) = index {
            entry.session.clear_timed_out_height(index);
        }

        // Whether this completion supplies the height: a block that is kept
        // here, or an empty-block completion authorized to release the height
        // globally (persisted block or non-block inventory).
        let mut supplied = allow_empty_block_supply && block.is_none();
        let mut should_request = true;
        if !allow_empty_block_supply
            && block.is_none()
            && let Some(idx) = index
            && idx > self.last_seen_persisted_index.saturating_add(1)
        {
            if self.deferred_block_heights.len() < 4096 {
                self.deferred_block_heights.insert(idx);
            }
            should_request = false;
        }
        let mut disconnect = None;

        let mut overflow_dropped = None;
        let mut evicted_dropped = if let Some(block_payload) = block {
            // Keep the fast-sync request pipeline full after each delivered block;
            // persistence may lag behind block download by many blocks.
            let index = block_payload.index();
            match validate_incoming_block(
                block_payload.as_ref(),
                entry.session.received_block.get(&index),
            ) {
                IncomingBlockOutcome::Store { index, hash } => {
                    if entry.session.store_received_block(index, hash) {
                        supplied = true;
                    } else {
                        // The index task is already complete. Requesting the
                        // same height while the buffer is still full is what
                        // turned one overflow into millions of repeat drops.
                        // The copies other sessions wait for stay requested.
                        should_request = false;
                        overflow_dropped = Some((index, hash));
                        let _ = super::peer_commands::expect_repeat(&entry.peer, hash);
                        note_received_block_drop(
                            &peer_ref,
                            index,
                            entry.session.received_block.len(),
                            entry.session.received_block_bytes(),
                        );
                    }
                }
                IncomingBlockOutcome::KeepExisting => supplied = true,
                IncomingBlockOutcome::Disconnect {
                    index,
                    reason,
                    hash_error,
                } => {
                    if let Some(error) = hash_error {
                        match reason {
                            IncomingBlockDisconnect::InvalidIncomingHash => {
                                warn!(
                                    target: "neo",
                                    peer = %peer_ref.id(),
                                    block_index = index,
                                    %error,
                                    "disconnecting peer after receiving block with unhashable header"
                                );
                            }
                            IncomingBlockDisconnect::ConflictingBlock => {}
                        }
                    }
                    disconnect = Some((reason.reason().to_string(), reason.fault()));
                }
            }
            // Later blocks evicted to make room are no longer held by this
            // peer; release their heights so another peer can supply them.
            Self::release_evicted_received(&entry.peer, &mut entry.session, self)
        } else {
            Vec::new()
        };
        if let Some(item) = overflow_dropped {
            evicted_dropped.push(item);
        }
        self.forget_unheld_hashes(&evicted_dropped);

        if supplied {
            if hash != HEADER_TASK_HASH {
                self.record_known_hash(hash);
            }
            if !allow_empty_block_supply {
                entry.session.available_tasks.remove(&hash);
            }
            self.release_inv_task(&hash);
        } else {
            entry.session.available_tasks.remove(&hash);
            if completed_inv {
                self.decrement_inv_task(&hash);
            }
        }
        // Otherwise the copies the other sessions still wait for are the only
        // way to get the height: a payload dropped here cancels none of them.

        if hash == HEADER_TASK_HASH {
            entry.session.available_tasks.remove(&hash);
        }

        // A received block keeps its height tracked until it is persisted.
        // Releasing it on receipt made the block look missing, so it was
        // requested again from every peer before persistence could catch up.
        if let Some(index) = index
            && entry.session.received_block.contains_key(&index)
        {
            entry.session.register_index_task(index);
        }

        // Single pass over all other sessions: clear supplied inventory/index
        // tasks and count remaining holders for `global_index_tasks`.
        let mut index_holders = 0usize;
        let need_session_scan = supplied || index.is_some();
        if need_session_scan {
            for other in self.sessions.values_mut() {
                if supplied {
                    if allow_empty_block_supply {
                        other.session.available_tasks.remove(&hash);
                    }
                    other.session.inv_tasks.remove(&hash);
                    // A session still holding the received block keeps the height
                    // tracked until the block is persisted; its redundant request
                    // is dropped, the block is not.
                    if let Some(idx) = index
                        && !other.session.received_block.contains_key(&idx)
                    {
                        other.session.index_tasks.remove(&idx);
                        other.session.note_height_supplied(idx);
                    }
                }
                if let Some(idx) = index
                    && other.session.index_tasks.contains_key(&idx)
                {
                    index_holders += 1;
                }
            }
        }
        if let Some(idx) = index {
            if entry.session.index_tasks.contains_key(&idx) {
                index_holders += 1;
            }
            self.global_index_tasks.remove(&idx);
            for _ in 0..index_holders {
                self.global_index_tasks.try_increment(idx);
            }
        }

        if let Some((reason, fault)) = disconnect {
            self.sessions.insert(peer_id, entry);
            if let Err(error) = disconnect_peer(&peer_ref, reason, fault) {
                warn!(
                    target: "neo",
                    peer = %peer_ref.id(),
                    %error,
                    "failed to disconnect peer after conflicting block"
                );
            }
            return;
        }

        if should_request {
            self.request_tasks_entry(&mut entry);
        }
        self.sessions.insert(peer_id, entry);
    }

    pub(super) fn on_persist_completed(&mut self, block: &Block) {
        let previous_index = self.last_seen_persisted_index;
        self.last_seen_persisted_index = block.index();
        self.last_persisted_at = std::time::Instant::now();
        if block.index() > previous_index {
            self.deferred_block_heights.clear();
        }
        let index = block.index();
        let hash = match persisted_block_hash(block) {
            Ok(hash) => hash,
            Err(error) => {
                warn!(
                    target: "neo",
                    block_index = index,
                    %error,
                    "skipping task-manager persist matching for unhashable persisted block"
                );
                return;
            }
        };

        // Persistence is sequential, so normally exactly this height was
        // released. Dropping it by key keeps the per-block cost independent of
        // how many heights are in flight; a jump still sweeps everything at or
        // below the persisted block.
        let sequential = index == previous_index.saturating_add(1);
        if sequential {
            self.global_index_tasks.remove(&index);
        } else {
            self.global_index_tasks.retain_tracked(|idx| *idx > index);
        }

        let session_count = self.sessions.len();
        let mut to_disconnect = Vec::new();
        let mut to_request = Vec::with_capacity(session_count);

        for (peer_id, entry) in &mut self.sessions {
            let mut released = false;
            if let Some(stored) = entry.session.remove_received_block(index) {
                match match_persisted_block(stored, &hash) {
                    PersistedBlockMatch::Matches => {
                        released = true;
                    }
                    PersistedBlockMatch::Mismatch => {
                        // The peer's copy differs from the block the chain
                        // committed at this height.
                        to_disconnect.push((entry.peer.clone(), Some(PeerFault::InvalidBlock)));
                    }
                }
            }
            if sequential {
                released |= entry.session.index_tasks.remove(&index).is_some();
                entry.session.note_height_supplied(index);
            } else {
                entry.session.index_tasks.retain(|&idx, _| idx > index);
                entry.session.prune_unanswered_up_to(index);
            }
            if released || !sequential {
                to_request.push(*peer_id);
            }
        }

        for (peer, fault) in to_disconnect {
            if let Err(error) =
                disconnect_peer(&peer, "persisted block hash mismatch".to_string(), fault)
            {
                warn!(
                    target: "neo",
                    peer = %peer.id(),
                    %error,
                    "failed to disconnect peer after mismatched block persistence"
                );
            }
        }

        for peer_id in to_request {
            self.request_tasks_for_peer(peer_id);
        }
    }

    pub(super) fn on_persist_failed(&mut self, index: u32) {
        self.release_block_heights(&[index]);
    }

    /// Releases heights dropped or evicted by the blockchain unverified cache
    /// so `TaskManager` re-requests them immediately without waiting for timeout.
    pub(super) fn release_block_heights(&mut self, heights: &[u32]) {
        if heights.is_empty() {
            return;
        }
        let session_ids: Vec<crate::p2p::PeerId> = self.sessions.keys().copied().collect();
        let mut has_frontier = false;
        let frontier = self.last_seen_persisted_index.saturating_add(1);
        for &index in heights {
            if index > frontier {
                if self.deferred_block_heights.len() < 4096 {
                    self.deferred_block_heights.insert(index);
                }
            } else {
                has_frontier = true;
            }
            for &peer_id in &session_ids {
                let mut repeat = None;
                self.with_session_mut(peer_id, |entry, this| {
                    entry.session.note_height_supplied(index);
                    if let Some(hash) = entry.session.remove_received_block(index) {
                        repeat = Some((entry.peer.clone(), hash));
                    }
                    if entry.session.complete_index_task(index) {
                        this.decrement_index_task(index);
                    }
                });
                if let Some((peer, hash)) = repeat {
                    self.forget_hash(&hash);
                    let _ = super::peer_commands::expect_repeat(&peer, hash);
                }
            }
        }
        if has_frontier {
            let ordered = self.ordered_sessions();
            for peer_id in ordered {
                self.request_tasks_for_peer(peer_id);
            }
        }
    }

    /// Processes a coalesced burst of persisted blocks and runs `request_tasks`
    /// once per affected peer instead of once per block.
    pub(super) fn on_persist_completed_batch(&mut self, blocks: &[Arc<Block>]) {
        if blocks.len() == 1 {
            self.on_persist_completed(blocks[0].as_ref());
            return;
        }
        let mut to_disconnect = Vec::new();
        let mut dirty_peers = std::collections::HashSet::new();

        for block in blocks {
            let index = block.index();
            let previous_index = self.last_seen_persisted_index;
            if index > self.last_seen_persisted_index {
                self.last_seen_persisted_index = index;
                self.last_persisted_at = std::time::Instant::now();
                self.deferred_block_heights.clear();
            }
            let Ok(hash) = persisted_block_hash(block.as_ref()) else {
                continue;
            };
            let sequential = index == previous_index.saturating_add(1);
            if sequential {
                self.global_index_tasks.remove(&index);
            } else {
                self.global_index_tasks.retain_tracked(|idx| *idx > index);
            }
            for (peer_id, entry) in &mut self.sessions {
                let mut released = false;
                if let Some(stored) = entry.session.remove_received_block(index) {
                    match match_persisted_block(stored, &hash) {
                        PersistedBlockMatch::Matches => {
                            released = true;
                        }
                        PersistedBlockMatch::Mismatch => {
                            to_disconnect.push((entry.peer.clone(), Some(PeerFault::InvalidBlock)));
                        }
                    }
                }
                if sequential {
                    released |= entry.session.index_tasks.remove(&index).is_some();
                    entry.session.note_height_supplied(index);
                } else {
                    entry.session.index_tasks.retain(|&idx, _| idx > index);
                    entry.session.prune_unanswered_up_to(index);
                }
                if released || !sequential {
                    dirty_peers.insert(*peer_id);
                }
            }
        }

        for (peer, fault) in to_disconnect {
            if let Err(error) =
                disconnect_peer(&peer, "persisted block hash mismatch".to_string(), fault)
            {
                warn!(
                    target: "neo",
                    peer = %peer.id(),
                    %error,
                    "failed to disconnect peer after mismatched block persistence"
                );
            }
        }
        for peer_id in dirty_peers {
            self.request_tasks_for_peer(peer_id);
        }
    }

    /// Recovers cleanly when the `PersistCompleted` broadcast channel lagged by
    /// pruning every task at or below the live ledger height.
    pub(super) fn on_persist_lagged(&mut self) {
        let Some(current_height) = self.system.as_ref().map(|sys| sys.current_block_index()) else {
            return;
        };
        if current_height > self.last_seen_persisted_index {
            self.last_seen_persisted_index = current_height;
            self.last_persisted_at = std::time::Instant::now();
            self.deferred_block_heights.clear();
        }
        self.global_index_tasks
            .retain_tracked(|idx| *idx > current_height);
        for entry in self.sessions.values_mut() {
            let stale: Vec<u32> = entry
                .session
                .received_block
                .keys()
                .copied()
                .filter(|&h| h <= current_height)
                .collect();
            for h in stale {
                entry.session.remove_received_block(h);
            }
            entry
                .session
                .index_tasks
                .retain(|&idx, _| idx > current_height);
            entry.session.prune_unanswered_up_to(current_height);
        }
        self.request_tasks_all();
    }
}
