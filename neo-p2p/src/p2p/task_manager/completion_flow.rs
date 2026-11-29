use super::block_validation::{
    IncomingBlockDisconnect, IncomingBlockOutcome, PersistedBlockMatch, match_persisted_block,
    persisted_block_hash, validate_incoming_block,
};
use super::peer_commands::disconnect as disconnect_peer;
use super::{HEADER_TASK_HASH, TaskManager};
use crate::p2p::{PeerFault, payloads::block::Block};
use neo_actors::ActorRef;
use neo_primitives::{RelayError, UInt256};
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{trace, warn};

fn note_received_block_drop(
    actor: &ActorRef,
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
        actor = %actor.path(),
        block_index,
        retained_blocks,
        retained_bytes,
        dropped,
        "dropping blocks: per-peer received-block budget exceeded"
    );
}

impl TaskManager {
    fn remove_available_task_from_all(&mut self, hash: &UInt256) {
        for entry in self.sessions.values_mut() {
            entry.session.available_tasks.remove(hash);
        }
    }

    fn record_known_hash(&mut self, hash: UInt256) {
        self.known_hashes.try_add(hash);
    }

    pub(super) fn complete_inventory(
        &mut self,
        actor: &ActorRef,
        hash: UInt256,
        block: Option<Block>,
        block_index: Option<u32>,
    ) {
        if hash != HEADER_TASK_HASH {
            self.record_known_hash(hash);
        }
        self.remove_available_task_from_all(&hash);

        let path = actor.path().to_string();
        let index = block.as_ref().map(Block::index).or(block_index);

        trace!(
            target: "neo",
            actor = %actor.path(),
            hash = %hash,
            block_index = ?block_index,
            has_block = block.is_some(),
            "inventory completed"
        );

        let Some(mut entry) = self.sessions.remove(&path) else {
            trace!(target: "neo", actor = %path, "inventory completion for unknown session");
            return;
        };

        let actor_ref = entry.actor.clone();

        // Any copy the peer sends proves that it has taken its last block
        // request out of its mailbox, so the next one may be sent.
        match (&block, block_index) {
            (Some(payload), _) => entry.session.note_block_arrived(payload.index()),
            (None, Some(index)) => entry.session.note_block_arrived(index),
            (None, None) => {}
        }

        if let Some(payload) = block.as_ref() {
            let payload_index = payload.index();
            let requested_here = entry.session.index_tasks.contains_key(&payload_index)
                || entry.session.inv_tasks.contains_key(&hash)
                || entry.session.received_block.contains_key(&payload_index);
            // A copy of a height that another session still waits for is a
            // late answer of a request this session no longer tracks, not an
            // unsolicited payload: keep it, the request it answers is FIFO on
            // the peer and may never arrive.
            if !requested_here && !self.global_index_tasks.is_tracked(&payload_index) {
                // Never retain unsolicited blocks: they are the cheapest way
                // for a peer to pin memory before validation. Nothing is
                // released, so no pending request is cancelled by a drop.
                trace!(
                    target: "neo",
                    actor = %actor_ref.path(),
                    block_index = payload_index,
                    hash = %hash,
                    "dropping unsolicited block payload"
                );
                self.sessions.insert(path.clone(), entry);
                return;
            }
        }

        // The completing session's own entries end here. The entries of the
        // other sessions are released below, and only when this completion
        // actually supplies the height.
        entry.session.complete_inv_task(&hash);

        if let Some(requested_at) =
            index.and_then(|index| entry.session.complete_index_task_at(index))
        {
            let latency = requested_at.elapsed();
            self.tick.latency_sum += latency;
            self.tick.latency_count += 1;
            self.tick.latency_max = self.tick.latency_max.max(latency);
        }

        // Whether this completion supplies the height: a block that is kept
        // here, or a payload dropped upstream because another copy was taken.
        let mut supplied = block.is_none();
        let mut should_request = true;
        let mut disconnect = None;

        if let Some(block_payload) = block {
            // Keep the fast-sync request pipeline full after each delivered block;
            // persistence may lag behind block download by many blocks.
            let index = block_payload.index();
            match validate_incoming_block(block_payload, entry.session.received_block.get(&index)) {
                IncomingBlockOutcome::Store { index, block } => {
                    if entry.session.store_received_block(index, block) {
                        supplied = true;
                    } else {
                        // The index task is already complete. Requesting the
                        // same height while the buffer is still full is what
                        // turned one overflow into millions of repeat drops.
                        // The copies other sessions wait for stay requested.
                        should_request = false;
                        note_received_block_drop(
                            &actor_ref,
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
                    remove_cached,
                } => {
                    if let Some(error) = hash_error {
                        match reason {
                            IncomingBlockDisconnect::InvalidIncomingHash => {
                                warn!(
                                    target: "neo",
                                    actor = %actor_ref.path(),
                                    block_index = index,
                                    %error,
                                    "disconnecting peer after receiving block with unhashable header"
                                );
                            }
                            IncomingBlockDisconnect::InvalidCachedHash => {
                                warn!(
                                    target: "neo",
                                    actor = %actor_ref.path(),
                                    block_index = index,
                                    %error,
                                    "discarding cached received block with unhashable header"
                                );
                            }
                            IncomingBlockDisconnect::ConflictingBlock => {}
                        }
                    }
                    if remove_cached {
                        entry.session.discard_received_block(index);
                    }
                    disconnect = Some((reason.reason().to_string(), reason.fault()));
                }
            }
            // Later blocks evicted to make room are no longer held by this
            // peer; release their heights so another peer can supply them.
            Self::release_evicted_received(&mut entry.session, self);
        }

        if supplied {
            // C# v3.11.2 `OnTaskCompleted` fully releases the global slots
            // (`globalInvTasks.Remove` / `globalIndexTasks.Remove`) and clears the
            // entry from every session, not only the sender's: with
            // MaxConcurrentTasks allowing the same hash/index to be assigned to
            // more than one session, leaving it behind would let a later timeout
            // steal the slot from whichever session was reassigned to it in the
            // meantime.
            self.release_inv_task(&hash);
            for other in self.sessions.values_mut() {
                other.session.inv_tasks.remove(&hash);
                // A session still holding the received block keeps the height
                // tracked until the block is persisted; its redundant request
                // is dropped, the block is not.
                if let Some(index) = index
                    && !other.session.received_block.contains_key(&index)
                {
                    other.session.index_tasks.remove(&index);
                    other.session.note_height_supplied(index);
                }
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

        self.sessions.insert(path.clone(), entry);
        if let Some(index) = index {
            self.retrack_index_task(index);
        }

        if let Some((reason, fault)) = disconnect {
            if let Err(error) = disconnect_peer(&actor_ref, reason, fault) {
                warn!(
                    target: "neo",
                    actor = %actor_ref.path(),
                    %error,
                    "failed to disconnect peer after conflicting block"
                );
            }
            return;
        }

        if should_request {
            self.request_tasks_for_path(&path);
        }
    }

    pub(super) fn on_persist_completed(&mut self, block: &Block) {
        let previous_index = self.last_seen_persisted_index;
        self.last_seen_persisted_index = block.index();
        self.last_persisted_at = std::time::Instant::now();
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

        for (path, entry) in &mut self.sessions {
            let mut released = false;
            if let Some(stored) = entry.session.remove_received_block(index) {
                match match_persisted_block(stored, &hash) {
                    PersistedBlockMatch::Matches => {
                        released = true;
                    }
                    PersistedBlockMatch::Mismatch => {
                        // The peer's copy differs from the block the chain
                        // committed at this height.
                        to_disconnect.push((entry.actor.clone(), Some(PeerFault::InvalidBlock)));
                    }
                    PersistedBlockMatch::Unhashable(error) => {
                        warn!(
                            target: "neo",
                            actor = %entry.actor.path(),
                            block_index = index,
                            %error,
                            "disconnecting peer after cached block hash failed during persistence match"
                        );
                        // Our own copy could not be hashed: not the peer's fault.
                        to_disconnect.push((entry.actor.clone(), None));
                    }
                }
            }
            if sequential {
                // Only the sessions that waited for this height lost a task,
                // so only they have a pipeline slot to refill. The others keep
                // their schedule; the timer round and the other completion
                // paths give them one whenever their state changes.
                released |= entry.session.index_tasks.remove(&index).is_some();
            } else {
                entry.session.index_tasks.retain(|&idx, _| idx > index);
            }
            if released || !sequential {
                to_request.push(path.clone());
            }
        }

        for (actor, fault) in to_disconnect {
            if let Err(error) =
                disconnect_peer(&actor, "persisted block hash mismatch".to_string(), fault)
            {
                warn!(
                    target: "neo",
                    actor = %actor.path(),
                    %error,
                    "failed to disconnect peer after mismatched block persistence"
                );
            }
        }

        for path in to_request {
            self.request_tasks_for_path(&path);
        }
    }

    pub(super) fn on_persist_failed(&mut self, index: u32) {
        // The payload already passed block verification. A local commit failure
        // must not be treated as an invalid peer block, but its completed task
        // and cached payload have to be released so the height can be requested
        // again instead of pinning the sliding window forever.
        let session_paths: Vec<String> = self.sessions.keys().cloned().collect();
        for path in session_paths {
            self.with_session_mut(&path, |entry, this| {
                entry.session.remove_received_block(index);
                if entry.session.complete_index_task(index) {
                    this.decrement_index_task(index);
                }
            });
        }
        self.request_tasks_all();
    }

    pub(super) fn on_relay_result(&mut self, result: &neo_ledger::RelayResult<()>) {
        // Handle relay result from blockchain
        //
        // RelayResult<()> is Result<(), RelayError> indicating whether the
        // inventory (block/transaction) was successfully relayed to the network.
        //
        // Success case (Ok(())): Inventory validated and added, normal flow continues
        //
        // Error cases are logged for monitoring only. This result carries no
        // peer, so no score can be taken from it; peer scoring happens where the
        // sender is known (`RemoteNode::on_relay_outcome`).

        if let Err(error) = result {
            match error {
                RelayError::ValidationFailed { message } => {
                    tracing::warn!(
                        target: "neo::p2p",
                        message = %message,
                        "block validation failed from peer"
                    );
                }
                RelayError::AlreadyExists { hash } => {
                    // Normal P2P behavior - multiple peers may send same block
                    tracing::trace!(
                        target: "neo::p2p",
                        hash = %hash,
                        "duplicate block received"
                    );
                }
                RelayError::TransactionInvalid { message } => {
                    tracing::warn!(
                        target: "neo::p2p",
                        message = %message,
                        "invalid transaction from peer"
                    );
                }
                RelayError::MempoolFull { current, max } => {
                    tracing::debug!(
                        target: "neo::p2p",
                        current = %current,
                        max = %max,
                        "mempool full, relay rejected"
                    );
                    // Future: Temporarily pause requesting transactions
                }
                _ => {
                    // Handle any other relay errors (InvalidHeight, etc.)
                    tracing::debug!(
                        target: "neo::p2p",
                        error = %error,
                        "relay failed"
                    );
                }
            }
        }
    }
}
