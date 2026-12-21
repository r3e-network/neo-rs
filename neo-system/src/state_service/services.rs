//! State-store service port owned by the state-service subsystem.
//!
//! Phase 1 S3 (Batch A): moved from `crate::state_service::services` so the port lives with
//! its vocabulary (`StateRoot`) ahead of the neo-state-service extraction.
//! `neo-system::services` re-exports it, preserving TypeId identity.

use super::StateRoot;
use neo_primitives::UInt256;
use std::sync::Arc;

/// State-store service trait backed by `StateRootStore`
/// (see `super::store`). The canonical ledger service trait
/// lives in `neo-ledger` (`neo_execution::ledger::services::LedgerService`).
pub trait StateStoreService: Send + Sync {
    /// Records a newly validated state root in the store.
    fn on_new_state_root(&self, state_root: StateRoot) -> bool;

    /// Records a newly validated state root and reports `(accepted, persisted)`.
    ///
    /// Returns `(true, true)` when the root was durably persisted, `(true, false)`
    /// when a future root was buffered in memory ahead of `local_root_index`
    /// (C# `StateStore._cache`), and `(false, false)` when rejected.
    fn on_new_state_root_status(&self, state_root: StateRoot) -> (bool, bool) {
        let accepted = self.on_new_state_root(state_root);
        (accepted, accepted)
    }

    /// Registers a callback invoked whenever a previously buffered future
    /// validated root is promoted to durable storage after its local block commits.
    fn set_validated_root_sink(
        &self,
        _sink: Arc<dyn Fn(crate::state_service::ValidatedRootPersisted) + Send + Sync>,
    ) {
    }

    /// Marks the start of a coalesced physical write-back batch so
    /// `on_local_root_committed` defers advancing `local_root_index` and
    /// promoting buffered future roots until physical storage has committed.
    fn begin_physical_batch(&self) {}

    /// Marks the end of a coalesced physical write-back batch. When `committed`
    /// is `true`, flushes deferred local-root advancements and promotes ready
    /// buffered future roots; when `false`, discards deferred batch markers.
    fn finish_physical_batch(&self, _committed: bool) {}

    /// Stages local-root progress in the block's atomic precommit snapshot.
    fn stage_local_root(
        &self,
        state_root: &StateRoot,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
    ) -> bool;

    /// Finishes a staged root after the block transaction commits successfully.
    fn on_local_root_committed(&self, state_root: &StateRoot) -> bool;

    /// Finishes a contiguous batch of already-committed local roots, letting
    /// implementations verify the durable record once at the batch tip.
    fn on_local_roots_batch_committed(&self, state_roots: &[StateRoot]) -> bool {
        state_roots
            .iter()
            .all(|sr| self.on_local_root_committed(sr))
    }

    /// Discards a staged marker when the surrounding block transaction rolls back.
    fn discard_staged_local_root(&self, index: u32);

    /// Get the current local root index
    fn local_root_index(&self) -> u64;

    /// Highest locally computed state-root height, or `None` if no root has been persisted yet.
    fn local_root_index_opt(&self) -> Option<u32> {
        Some(u32::try_from(self.local_root_index()).unwrap_or(u32::MAX))
    }

    /// Get the current validated root index
    fn validated_root_index(&self) -> u64;

    /// Highest quorum-validated state-root height, or `None` if none has been accepted yet.
    fn validated_root_index_opt(&self) -> Option<u32> {
        Some(u32::try_from(self.validated_root_index()).unwrap_or(u32::MAX))
    }

    /// Set a fetcher for reference state roots
    fn set_reference_root_fetcher(
        &self,
        fetcher: Arc<dyn Fn(u32) -> Option<UInt256> + Send + Sync>,
    );

    /// Flush pending state changes to storage
    fn flush(&self);
}
