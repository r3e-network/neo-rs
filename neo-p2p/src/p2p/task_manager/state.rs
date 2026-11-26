use super::TaskManager;
use crate::p2p::P2PContext;
use crate::p2p::sessions::task_session::TaskSession;
use neo_actors::ActorContext;
use neo_ledger::{PersistCompleted, PersistFailed};
use neo_primitives::UInt256;
use std::sync::Arc;
use tracing::trace;

impl TaskManager {
    pub(super) fn attach_system(&mut self, context: Arc<dyn P2PContext>, ctx: &ActorContext) {
        trace!(target: "neo", "task manager attached to system context");
        let capacity = context.mempool_capacity().max(100);
        self.known_hashes.set_capacity(capacity);
        self.last_seen_persisted_index = context.current_block_index();
        self.last_persisted_at = std::time::Instant::now();
        let stream = context.event_stream();
        stream.subscribe::<PersistCompleted>(ctx.self_ref());
        stream.subscribe::<PersistFailed>(ctx.self_ref());
        stream.subscribe::<neo_ledger::RelayResult<()>>(ctx.self_ref());
        self.event_stream = Some(stream);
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
    pub(super) fn release_evicted_received(session: &mut TaskSession, manager: &mut Self) {
        for index in session.drain_evicted_received_blocks() {
            if session.complete_index_task(index) {
                manager.decrement_index_task(index);
            }
        }
    }

    /// Re-counts an index task from the sessions that still track it.
    ///
    /// A received block keeps its height tracked until it is persisted. When
    /// a duplicate of that block arrives from another peer, only that peer's
    /// entry is released; the global count is rebuilt from what remains.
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
