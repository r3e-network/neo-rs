//! Isolated snapshot-backed block-range replay and RAII handler suspension
//! helpers used by offline dual-lane `.acc` import.

use super::empty_fast_path::EmptyBatchFastState;
use super::engine_port::{NativeEnginePool, SystemEngineFactory, TxOverlayPool};
use super::simple_tx_fast_path::SimpleTxFastState;
use super::snapshot_store::SystemSnapshotStore;
use super::*;
use crate::events::handlers::{CommittedHandler, CommittingHandler};
use neo_execution::ledger::TransactionLoopStrategy;
use neo_storage::persistence::{RangeOverlayStore, StoreSnapshot};

/// RAII guard that temporarily suspends all non-`StateService` committing and
/// committed handlers as well as `StateReadsService` collection on a
/// [`NeoSystem`], restoring them unconditionally on drop.
///
/// Used by dual-lane offline `.acc` import so Lane 0 can advance the canonical
/// chain store and MPT `StateService` at full fast-path speed while parallel
/// replay workers compute `ApplicationLogs`, `TokensTracker`, and `StateReads`
/// off pinned MVCC snapshots.
pub struct NonStateHandlersSuspendGuard {
    context: Arc<NeoSystemContext>,
    state_reads: Arc<crate::state_reads::StateReadsService>,
    saved_committing: Vec<Arc<dyn CommittingHandler + Send + Sync>>,
    saved_committed: Vec<Arc<dyn CommittedHandler + Send + Sync>>,
    saved_state_reads_enabled: bool,
    restored: bool,
}

impl std::fmt::Debug for NonStateHandlersSuspendGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NonStateHandlersSuspendGuard")
            .field("saved_committing", &self.saved_committing.len())
            .field("saved_committed", &self.saved_committed.len())
            .field("saved_state_reads_enabled", &self.saved_state_reads_enabled)
            .field("restored", &self.restored)
            .finish()
    }
}

impl NonStateHandlersSuspendGuard {
    /// Returns whether `StateReadsService` was enabled prior to suspension.
    #[must_use]
    pub fn state_reads_was_enabled(&self) -> bool {
        self.saved_state_reads_enabled
    }

    /// Restores the suspended handlers and `StateReadsService` state early.
    pub fn restore(mut self) {
        self.restore_inner();
    }

    fn restore_inner(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        *self.context.committing_handlers.write() = std::mem::take(&mut self.saved_committing);
        *self.context.committed_handlers.write() = std::mem::take(&mut self.saved_committed);
        self.state_reads.set_enabled(self.saved_state_reads_enabled);
    }
}

impl Drop for NonStateHandlersSuspendGuard {
    fn drop(&mut self) {
        self.restore_inner();
    }
}

struct NoopRuntimeCache;

impl RuntimeCacheSink for NoopRuntimeCache {
    fn record_block(&self, _block: &Block) -> Result<(), String> {
        Ok(())
    }

    fn record_tip(&self, _index: u32) {}

    fn broadcast_block_received(&self, _block_hash: UInt256, _block_height: u32) {}
}

struct NoopEvidenceSink;

impl EvidenceSink for NoopEvidenceSink {
    fn available_capacity(&self) -> usize {
        0
    }

    fn try_emit(&self, _observation: &FaultObservation) -> bool {
        false
    }

    fn record_dropped(&self, _dropped: u64) {}
}

impl NeoSystem {
    /// Suspends all committing/committed handlers other than
    /// `StateServiceCommitHandlers` and disables `StateReadsService` collection
    /// until the returned guard is dropped.
    ///
    /// Invalidates cached fast-block state so Lane 0 immediately picks up
    /// `sole_state_service_handlers` (`StateRootBatchSession` / async Stage-B).
    #[must_use]
    pub fn suspend_non_state_service_handlers_and_state_reads(
        &self,
    ) -> NonStateHandlersSuspendGuard {
        let context = self.context();
        let state_ptr = self
            .state_commit_handlers()
            .map(|handlers| Arc::as_ptr(&handlers).cast::<()>());

        let saved_committing = {
            let mut guard = context.committing_handlers.write();
            let original = guard.clone();
            if let Some(expected_ptr) = state_ptr {
                guard.retain(|handler| Arc::as_ptr(handler).cast::<()>() == expected_ptr);
            } else {
                guard.clear();
            }
            original
        };

        let saved_committed = {
            let mut guard = context.committed_handlers.write();
            let original = guard.clone();
            if let Some(expected_ptr) = state_ptr {
                guard.retain(|handler| Arc::as_ptr(handler).cast::<()>() == expected_ptr);
            } else {
                guard.clear();
            }
            original
        };

        let saved_state_reads_enabled = self.state_reads.is_enabled();
        self.state_reads.set_enabled(false);
        self.empty_fast_cache.lock().take();
        self.simple_tx_fast_cache.lock().take();

        NonStateHandlersSuspendGuard {
            context,
            state_reads: Arc::clone(&self.state_reads),
            saved_committing,
            saved_committed,
            saved_state_reads_enabled,
            restored: false,
        }
    }

    /// Replays a contiguous slice of verified blocks against an isolated
    /// [`RangeOverlayStore`] layered on top of `base_snapshot` (which must
    /// capture the exact canonical chain state immediately preceding
    /// `blocks[0]`).
    ///
    /// Never mutates the main store, runtime caches, MPT state store, or event
    /// bus. Empty blocks (`index > 0 && transactions.is_empty()`) execute via
    /// [`EmptyBatchFastState`] with exact synthesized receipts; non-empty blocks
    /// (and any empty-block decline) execute canonically (`ExecutionMode::Canonical`)
    /// with a fresh [`neo_storage::BlockStateReadsCollector`] when
    /// `collect_state_reads` is `true`.
    ///
    /// For every block in ascending order, `on_block` receives:
    /// - `&Block`: the executed block,
    /// - `&PersistenceDataCache`: post-block snapshot state (with any
    ///   `state_reads_collector` already detached),
    /// - `&[ApplicationExecuted]`: canonical execution receipts (empty when
    ///   `capture_receipts == false`),
    /// - `Option<Vec<(Vec<u8>, Vec<u8>)>>`: sorted `state_reads` for non-empty
    ///   blocks when `collect_state_reads == true`, or `None` for empty blocks /
    ///   genesis / disabled collection.
    pub fn replay_block_range_on_snapshot<F>(
        &self,
        base_snapshot: Arc<dyn StoreSnapshot>,
        blocks: &[Arc<Block>],
        collect_state_reads: bool,
        capture_receipts: bool,
        mut on_block: F,
    ) -> Result<(), String>
    where
        F: FnMut(
            &Block,
            &PersistenceDataCache,
            &[ApplicationExecuted],
            Option<Vec<(Vec<u8>, Vec<u8>)>>,
        ) -> Result<(), String>,
    {
        if blocks.is_empty() {
            return Ok(());
        }

        let context = self.context();
        let overlay_store = Arc::new(RangeOverlayStore::new(base_snapshot));
        let max_height = blocks.last().map_or(0, |b| b.index());

        let native_engine_pool: NativeEnginePool = Arc::new(Mutex::new(Vec::with_capacity(4)));
        let tx_overlay_pool: TxOverlayPool = Arc::new(Mutex::new(Vec::with_capacity(4)));
        let native_method_cache = Arc::new(Mutex::new(
            neo_execution::application_engine::NativeContractsCache::default(),
        ));
        let stats = Arc::new(ExecutionStats::default());
        let recorder = Arc::new(ExecutionRecorder::default());
        let runtime_cache = NoopRuntimeCache;
        let evidence = NoopEvidenceSink;
        let mut empty_fast_state: Option<EmptyBatchFastState> = None;
        let mut simple_fast_state: Option<SimpleTxFastState> = None;
        let mut simple_ran_since_empty = false;
        let mut empty_ran_since_simple = false;

        for block in blocks {
            if block.index() > 0 && block.transactions.is_empty() {
                let tx = StoreTransaction::from_snapshot_with_config(
                    overlay_store.snapshot(),
                    DataCacheConfig {
                        track_reads_in_write_cache: false,
                        enable_hot_key_cache: false,
                        ..Default::default()
                    },
                );
                if simple_ran_since_empty {
                    if let Some(st) = empty_fast_state.as_mut() {
                        if st.is_clean_for_reuse()
                            && st.can_reuse_for_range(block.index(), max_height)
                        {
                            st.invalidate_cached_gas_and_voter_state();
                        } else {
                            empty_fast_state = None;
                        }
                    }
                    simple_ran_since_empty = false;
                }
                if empty_fast_state.is_none() {
                    empty_fast_state = EmptyBatchFastState::try_init(
                        tx.cache().data_cache(),
                        context.settings(),
                        block.index(),
                        max_height,
                    );
                }
                if let Some(state) = empty_fast_state.as_mut()
                    && state.can_handle_block(block)
                {
                    let block_hash = block.hash();
                    if let Some(receipts) = state.apply_block_writes_with_receipts(
                        tx.cache().data_cache(),
                        block,
                        &block_hash,
                        capture_receipts,
                        false,
                        false,
                    )? {
                        on_block(block.as_ref(), tx.cache().data_cache(), &receipts, None)?;
                        tx.commit().map_err(|error| error.to_string())?;
                        empty_ran_since_simple = true;
                        continue;
                    }
                }
                // Decline or ineligible empty block: discard uncommitted tx and
                // fall through to canonical execution.
                empty_fast_state = None;
                simple_fast_state = None;
            } else if !collect_state_reads
                && block.index() > 0
                && !block.transactions.is_empty()
                && SimpleTxFastState::is_block_script_candidate(block)
            {
                let tx = StoreTransaction::from_snapshot_with_config(
                    overlay_store.snapshot(),
                    DataCacheConfig {
                        track_reads_in_write_cache: false,
                        enable_hot_key_cache: false,
                        ..Default::default()
                    },
                );
                if empty_ran_since_simple {
                    if let Some(st) = simple_fast_state.as_mut() {
                        let reusable = st.can_reuse_at_height(block.index())
                            && st.invalidate_cached_gas_and_voter_state(tx.cache().data_cache());
                        if !reusable {
                            simple_fast_state = None;
                        }
                    }
                    empty_ran_since_simple = false;
                }
                if simple_fast_state.is_none() {
                    simple_fast_state = SimpleTxFastState::try_init(
                        tx.cache().data_cache(),
                        &context.settings(),
                        &self.native_services,
                        &native_method_cache,
                        block.index(),
                    )?;
                }
                if let Some(state) = simple_fast_state.as_mut() {
                    let block_hash = block.hash();
                    if let Some(receipts) = state.apply_block_writes_with_receipts(
                        tx.cache().data_cache(),
                        &self.native_services,
                        block,
                        &block_hash,
                        capture_receipts,
                        false,
                        stats.as_ref(),
                        None,
                    )? {
                        on_block(block.as_ref(), tx.cache().data_cache(), &receipts, None)?;
                        tx.commit().map_err(|error| error.to_string())?;
                        simple_ran_since_empty = true;
                        continue;
                    }
                }
                empty_fast_state = None;
                simple_fast_state = None;
            } else {
                empty_fast_state = None;
                simple_fast_state = None;
            }

            let block_tracks_reads =
                collect_state_reads && block.index() > 0 && !block.transactions.is_empty();
            let collector =
                block_tracks_reads.then(|| Arc::new(neo_storage::BlockStateReadsCollector::new()));

            recorder.reset_for_next_block();
            recorder.set_materialize_executed(capture_receipts);
            if capture_receipts {
                recorder.reserve_executions(block.transactions.len().saturating_add(2));
            }

            let store =
                SystemSnapshotStore::new(Arc::clone(&overlay_store) as Arc<dyn Store>, None);
            let execution_mode = if collect_state_reads {
                ExecutionMode::Canonical
            } else {
                ExecutionMode::Auto
            };
            let engines = SystemEngineFactory {
                settings: context.settings(),
                native_services: self.native_services.clone(),
                native_method_cache: Arc::clone(&native_method_cache),
                native_engine_pool: Some(Arc::clone(&native_engine_pool)),
                tx_overlay_pool: Some(Arc::clone(&tx_overlay_pool)),
                recorder: Arc::clone(&recorder),
                execution_mode,
                stats: Arc::clone(&stats),
                hybrid_fast_ctx: std::sync::OnceLock::new(),
                state_reads_collector: collector.clone(),
            };
            let options = PersistOptions {
                fast_sync: true,
                update_runtime_cache: false,
                capture_receipts: Some(capture_receipts),
            };
            let block_stm_loop = (!collect_state_reads && block.transactions.len() >= 2)
                .then(|| super::super::BlockStmTransactionLoop::new(Arc::clone(&stats)));
            let loop_strategy: Option<&dyn TransactionLoopStrategy> = block_stm_loop
                .as_ref()
                .map(|s| s as &dyn TransactionLoopStrategy);

            neo_execution::ledger::persist_block_with_loop_strategy_arc(
                Arc::clone(block),
                &store,
                &engines,
                &runtime_cache,
                &evidence,
                &[],
                &options,
                None,
                loop_strategy,
            )
            .map_err(|error| error.to_string())?;

            let executed = if capture_receipts {
                recorder.take_executions()
            } else {
                Vec::new()
            };
            let reads = collector.map(|c| c.drain_sorted());
            let post_tx = StoreTransaction::from_snapshot_with_config(
                overlay_store.snapshot(),
                DataCacheConfig {
                    track_reads_in_write_cache: false,
                    enable_hot_key_cache: false,
                    ..Default::default()
                },
            );
            on_block(
                block.as_ref(),
                post_tx.cache().data_cache(),
                &executed,
                reads,
            )?;
        }

        // Explicitly drop `overlay_store` before returning so the pinned
        // `base_snapshot` (MDBX RO txn) is released immediately.
        drop(overlay_store);
        Ok(())
    }
}
