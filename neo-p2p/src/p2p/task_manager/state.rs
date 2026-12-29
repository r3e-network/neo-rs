use super::TaskManager;
use crate::PeerRef;
use crate::p2p::P2PContext;
use crate::p2p::sessions::task_session::TaskSession;
use neo_primitives::UInt256;
use std::sync::Arc;
use tracing::trace;

impl TaskManager {
    pub(super) fn attach_system(&mut self, context: Arc<dyn P2PContext>) {
        trace!(target: "neo", "task manager attached to system context");
        let capacity = context.mempool_capacity().max(100);
        self.known_hashes.set_capacity(capacity);
        self.last_seen_persisted_index = context.current_block_index();
        self.last_persisted_at = std::time::Instant::now();
        self.system = Some(context);
    }

    pub(super) fn increment_inv_task(&mut self, hash: UInt256) -> bool {
        self.global_inv_tasks.try_increment(hash)
    }

    pub(super) fn decrement_inv_task(&mut self, hash: &UInt256) {
        self.global_inv_tasks.decrement(hash);
    }

    pub(super) fn increment_index_task(&mut self, index: u32) -> bool {
        self.global_index_tasks.try_increment(index)
    }

    pub(super) fn decrement_index_task(&mut self, index: u32) {
        self.global_index_tasks.decrement(&index);
    }

    /// Fully releases a hash task, mirroring C# `globalInvTasks.Remove(hash)`.
    pub(super) fn release_inv_task(&mut self, hash: &UInt256) {
        self.global_inv_tasks.remove(hash);
    }

    /// Releases the index tasks of blocks a session dropped without persisting
    /// them, so other peers can be asked for those heights again.
    pub(super) fn release_evicted_received(
        peer: &PeerRef,
        session: &mut TaskSession,
        manager: &mut Self,
    ) -> Vec<(u32, UInt256)> {
        let frontier = manager.last_seen_persisted_index.saturating_add(1);
        let dropped = session.drain_evicted_received_blocks();
        for &(index, hash) in &dropped {
            let _ = super::peer_commands::expect_repeat(peer, hash);
            if index > frontier && manager.deferred_block_heights.len() < 4096 {
                manager.deferred_block_heights.insert(index);
            }
            if session.complete_index_task(index) {
                manager.decrement_index_task(index);
            }
        }
        dropped
    }

    /// Removes dropped block hashes from `known_hashes` when no session still
    /// holds `(index, hash)` in `received_block`.
    pub(super) fn forget_unheld_hashes(&mut self, dropped: &[(u32, UInt256)]) {
        for &(index, hash) in dropped {
            let still_held = self
                .sessions
                .values()
                .any(|entry| entry.session.received_block.get(&index) == Some(&hash));
            if !still_held {
                self.forget_hash(&hash);
            }
        }
    }

    /// Re-counts an index task from the sessions that still track it.
    pub(super) fn retrack_index_task(&mut self, index: u32) {
        self.global_index_tasks.remove(&index);
        for entry in self.sessions.values() {
            if entry.session.index_tasks.contains_key(&index) {
                self.global_index_tasks.try_increment(index);
            }
        }
    }

    pub(super) fn forget_hash(&mut self, hash: &UInt256) {
        self.known_hashes.remove(hash);
    }

    pub(super) fn is_known_hash(&self, hash: &UInt256) -> bool {
        self.known_hashes.contains(hash)
    }
}
