use super::empty_fast_path::{EmptyBatchFastState, SingleEmptyFastCache};
use super::simple_tx_fast_path::{SimpleTxFastState, SingleSimpleTxFastCache};
use super::snapshot_store::SystemSnapshotStore;
use super::write_back::EmptyBlockProfileGuard;
use super::*;
use neo_execution::ledger::persistence::{CommitContext, StageContext};

/// RAII scope bracketing a coalesced physical write-back batch so `StateStoreService`
/// defers advancing `local_root_index` and promoting buffered future validated roots
/// until `store.finish_block_batch()?` durably commits storage.
pub(super) struct PhysicalBatchGuard {
    state_store: Option<Arc<dyn crate::services::StateStoreService>>,
}

impl PhysicalBatchGuard {
    pub(super) fn enter(state_store: Option<Arc<dyn crate::services::StateStoreService>>) -> Self {
        if let Some(ref store) = state_store {
            store.begin_physical_batch();
        }
        Self { state_store }
    }

    pub(super) fn commit(mut self) {
        if let Some(store) = self.state_store.take() {
            store.finish_physical_batch(true);
        }
    }
}

impl Drop for PhysicalBatchGuard {
    fn drop(&mut self) {
        if let Some(store) = self.state_store.take() {
            store.finish_physical_batch(false);
        }
    }
}

/// RAII scope coalescing `FlatHistoryStore` reverse-changeset writes across an
/// entire physical write-back batch (empty and non-empty blocks alike) into a
/// single `append_blocks_batch` call, using non-durable appends during fast sync.
pub(super) struct FlatHistoryBatchGuard {
    handlers: Option<Arc<crate::state_service::StateServiceCommitHandlers>>,
    durable: bool,
}

impl FlatHistoryBatchGuard {
    pub(super) fn enter(
        handlers: Option<Arc<crate::state_service::StateServiceCommitHandlers>>,
        durable: bool,
    ) -> Self {
        if let Some(ref h) = handlers {
            h.begin_flat_history_batch();
        }
        Self { handlers, durable }
    }

    pub(super) fn commit(mut self) {
        if let Some(h) = self.handlers.take() {
            h.finish_flat_history_batch(true, self.durable);
        }
    }
}

impl Drop for FlatHistoryBatchGuard {
    fn drop(&mut self) {
        if let Some(h) = self.handlers.take() {
            h.finish_flat_history_batch(false, false);
        }
    }
}

/// RAII scope deferring Stage-B async MPT submissions until the outermost
/// Stage-A physical write-back transaction commits.
pub(super) struct AsyncStateRootBatchGuard {
    handlers: Option<Arc<crate::state_service::StateServiceCommitHandlers>>,
}

impl AsyncStateRootBatchGuard {
    pub(super) fn enter(
        handlers: Option<Arc<crate::state_service::StateServiceCommitHandlers>>,
    ) -> Self {
        if let Some(ref h) = handlers {
            h.begin_async_batch();
        }
        Self { handlers }
    }

    pub(super) fn commit(mut self) -> Result<(), String> {
        if let Some(h) = self.handlers.take() {
            h.finish_async_batch(true).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

impl Drop for AsyncStateRootBatchGuard {
    fn drop(&mut self) {
        if let Some(h) = self.handlers.take() {
            let _ = h.finish_async_batch(false);
        }
    }
}

const ALLOWED_FAST_NATIVE_MASK: u32 =
    PersistenceDataCache::native_contract_mask_bit(neo_execution::LedgerContract::ID)
        | PersistenceDataCache::native_contract_mask_bit(neo_execution::GasToken::ID);

#[inline]
fn unwrap_or_clone_block(block: Arc<Block>) -> Block {
    Arc::try_unwrap(block).unwrap_or_else(|arc| (*arc).clone())
}

impl NeoSystem {
    /// Persists a block through the configured execution and commit pipeline.
    pub fn persist_block(&self, block: Block) -> Result<(), String> {
        self.persist_block_arc(Arc::new(block))
    }

    /// Drops process-local execution caches after an offline state import
    /// replaces the persisted contract state.
    pub fn clear_execution_caches_after_state_import(&self) {
        *self.empty_fast_cache.lock() = None;
        *self.simple_tx_fast_cache.lock() = None;
        *self.native_method_cache.lock() = Default::default();
        if let Some(cache) = self.context().shared_hot_key_cache.as_ref() {
            cache.clear();
        }
        neo_execution::application_engine::invalidate_global_contract_metadata_cache();
        neo_execution::NeoToken::clear_gas_per_block_memo();
    }

    /// Re-anchors in-memory [`LedgerContext`] and [`HeaderCache`] windows to the
    /// current persisted `LedgerContract` tip after an offline archive import.
    pub fn reanchor_runtime_caches_to_store_tip(&self) -> Result<(), String> {
        let store_cache = self.store_cache();
        let ledger_contract = neo_execution::LedgerContract::new();
        let current_height = ledger_contract
            .current_index(&store_cache)
            .map_err(|e| e.to_string())?;
        let Some(tip_block) = ledger_contract
            .get_block(
                &store_cache,
                neo_execution::native::ledger_contract::HashOrIndex::Index(current_height),
            )
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let tip_header = tip_block.header.clone();
        let context = self.context();
        context
            .ledger_handle()
            .reanchor_to_tip(tip_block)
            .map_err(|e| e.to_string())?;
        context.header_cache().reset_to_tip(Some(tip_header));
        Ok(())
    }

    /// Zero-clone `Arc<Block>` entry point for [`Self::persist_block`].
    pub fn persist_block_arc(&self, block: Arc<Block>) -> Result<(), String> {
        self.persist_block_internal_arc(block, true, self.execution_mode(), false)
            .map(|_| ())
    }

    /// Persists a block with an explicitly selected execution engine.
    pub fn persist_block_with_execution_mode(
        &self,
        block: Block,
        execution_mode: ExecutionMode,
    ) -> Result<(), String> {
        self.persist_block_internal(block, true, execution_mode, false)
            .map(|_| ())
    }

    /// Persists a block and returns the actual native and transaction execution receipts.
    pub fn persist_block_with_receipts(
        &self,
        block: Block,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        self.persist_block_internal(block, true, self.execution_mode(), true)
    }

    /// Persists with receipts and an explicitly selected execution engine.
    pub fn persist_block_with_receipts_and_execution_mode(
        &self,
        block: Block,
        execution_mode: ExecutionMode,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        self.persist_block_internal(block, true, execution_mode, true)
    }

    /// Verifies a block taken from an offline source (an `.acc` archive, a NeoFS
    /// container) before an import persists it.
    ///
    /// Such a block never went through the P2P block pipeline, and the file it
    /// came from is only as trustworthy as the channel that delivered it. It
    /// therefore gets the acceptance check of a peer-sent block
    /// (`neo_execution::ledger::verify_block`): body integrity, then the header against its
    /// predecessor, including the validator signature, then every transaction.
    /// The transaction admission step is stricter than Neo C# v3.11.6
    /// archive replay, where decoding checks the body and `Block.Verify`
    /// checks the header. Some historical transactions fail admission.
    ///
    /// `parent` is the verified header of the predecessor when that block is not
    /// in the store yet, which is the case for every block of a write-back run
    /// after the first; `None` resolves the predecessor from the store.
    ///
    /// `run_headers` is the run-local header view for batched import. Version-1
    /// witnesses need `prev_prev` and earlier script-carrying headers that may
    /// still be unpersisted; `None` falls back to the live `header_cache`.
    ///
    /// # Errors
    ///
    /// Returns the failing rule if the block does not verify. Nothing is
    /// persisted or poisoned either way.
    pub fn verify_imported_block(
        &self,
        parent: Option<&neo_protocol::payloads::Header>,
        block: &neo_protocol::payloads::Block,
        run_headers: Option<&neo_execution::ledger::HeaderCache>,
    ) -> Result<(), String> {
        self.verify_imported_block_header(parent, block, run_headers)?;
        self.verify_imported_block_transactions(block)
    }

    /// [`Self::verify_imported_block`] with transaction checks against `snapshot`.
    ///
    /// Header verification reads `run_headers` when the caller supplies the
    /// unpersisted run view, otherwise the live `header_cache`, and falls back
    /// to the committed store. Transaction expiry, presence, conflicts and fees
    /// must see the snapshot that already includes earlier blocks of the same
    /// write-back run (tip = H-1 for block H).
    pub fn verify_imported_block_against(
        &self,
        parent: Option<&neo_protocol::payloads::Header>,
        block: &neo_protocol::payloads::Block,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
        run_headers: Option<&neo_execution::ledger::HeaderCache>,
    ) -> Result<(), String> {
        self.verify_imported_block_header(parent, block, run_headers)?;
        self.verify_imported_block_transactions_against(block, snapshot)
    }

    fn verify_imported_block_header(
        &self,
        parent: Option<&neo_protocol::payloads::Header>,
        block: &neo_protocol::payloads::Block,
        run_headers: Option<&neo_execution::ledger::HeaderCache>,
    ) -> Result<(), String> {
        let index = block.index();
        neo_execution::ledger::verify_block_integrity(block).map_err(|error| {
            format!("imported block {index} failed the body integrity check: {error}")
        })?;
        let store_cache = self.store_cache();
        let settings = self.settings();
        let live_headers = self.context().header_cache();
        let header_cache = run_headers.unwrap_or(live_headers.as_ref());
        let verified = match parent {
            Some(parent) => neo_execution::ledger::verify_header_after_with_cache(
                parent,
                &block.header,
                settings,
                &store_cache,
                Some(header_cache),
            ),
            None => neo_execution::ledger::verify_header(&block.header, settings, &store_cache),
        };
        if !verified {
            return Err(format!(
                "imported block {index} failed header verification: it is not signed by the validators of the chain"
            ));
        }
        Ok(())
    }

    /// Verifies the transactions of an imported block whose body integrity and
    /// header were already checked.
    ///
    /// Offline import may skip a redundant header check after a producer-thread
    /// preverify, but transaction witnesses, expiry, fees, conflicts and policy
    /// still have to run before persist. Empty bodies succeed immediately.
    ///
    /// # Errors
    ///
    /// Returns the failing rule if any transaction does not verify. Nothing is
    /// persisted or poisoned either way.
    pub fn verify_imported_block_transactions(
        &self,
        block: &neo_protocol::payloads::Block,
    ) -> Result<(), String> {
        let store_cache = self.store_cache();
        self.verify_imported_block_transactions_against(block, store_cache.data_cache())
    }

    /// [`Self::verify_imported_block_transactions`] against an explicit snapshot.
    ///
    /// Batched import uses the overlay that already includes prior blocks of
    /// the same run (tip = H-1 for block H).
    pub fn verify_imported_block_transactions_against(
        &self,
        block: &neo_protocol::payloads::Block,
        snapshot: &neo_storage::persistence::PersistenceDataCache,
    ) -> Result<(), String> {
        let index = block.index();
        let settings = self.settings();
        neo_execution::ledger::verify_block_transactions(&block.transactions, settings, snapshot)
            .map_err(|(tx_index, result)| {
                format!(
                    "imported block {index} failed transaction verification at index {tx_index}: {result:?}"
                )
            })?;
        Ok(())
    }

    /// Persists an imported block without retaining it in online runtime caches.
    ///
    /// The block is persisted as given: nothing is verified here, which is what
    /// a validator needs for a block it is about to sign back. A block that came
    /// from an untrusted source must go through [`Self::verify_imported_block`]
    /// first, or at least [`Self::verify_imported_block_transactions`] after a
    /// header preverify.
    pub fn persist_block_without_runtime_cache(
        &self,
        block: neo_protocol::payloads::Block,
    ) -> CoreResult<Vec<ApplicationExecuted>> {
        self.persist_block_without_runtime_cache_with_execution_mode(block, self.execution_mode())
    }

    /// Persists an imported block with an explicitly selected execution engine.
    pub fn persist_block_without_runtime_cache_with_execution_mode(
        &self,
        block: neo_protocol::payloads::Block,
        execution_mode: ExecutionMode,
    ) -> CoreResult<Vec<ApplicationExecuted>> {
        self.persist_block_internal(block, false, execution_mode, true)
            .map_err(CoreError::system)
    }

    /// Maximum number of contiguous blocks coalesced by [`Self::persist_block_batch`].
    pub const MAX_SYNC_WRITE_BACK_BLOCKS: usize = 512;

    /// Persists a contiguous run of blocks (empty or transaction-bearing) through
    /// the canonical pipeline, committing all state and MPT changes in one
    /// atomic physical store transaction.
    ///
    /// On any failure mid-batch, this instance is poisoned (because logical
    /// runtime state or callbacks from earlier heights may have fired even
    /// though the physical batch commit did not execute).
    pub fn persist_block_batch(&self, blocks: Vec<Block>) -> Result<usize, String> {
        self.persist_block_batch_arcs(blocks.into_iter().map(Arc::new).collect())
    }

    /// Persists an imported block without retaining it in online runtime caches
    /// and without materializing execution receipts when no participant needs them.
    pub fn persist_block_without_runtime_cache_discarding_receipts(
        &self,
        block: neo_protocol::payloads::Block,
    ) -> CoreResult<()> {
        self.persist_block_internal(block, false, self.execution_mode(), false)
            .map(|_| ())
            .map_err(CoreError::system)
    }

    /// Zero-clone `Arc<Block>` batch entry point for offline `.acc` import that
    /// shares all fast batch kernels (`EmptyBatchFastState`, `SimpleTxFastState`,
    /// `StateRootBatchSession`) without populating online runtime caches.
    pub fn persist_block_batch_arcs_without_runtime_cache(
        &self,
        blocks: Vec<Arc<Block>>,
    ) -> Result<usize, String> {
        self.persist_block_batch_arcs_inner(blocks, false, Self::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS)
    }

    /// Zero-clone `Arc<Block>` entry point for [`Self::persist_block_batch`].
    pub fn persist_block_batch_arcs(&self, blocks: Vec<Arc<Block>>) -> Result<usize, String> {
        self.persist_block_batch_arcs_inner(blocks, true, Self::MAX_SYNC_WRITE_BACK_BLOCKS)
    }

    fn persist_block_batch_arcs_inner(
        &self,
        blocks: Vec<Arc<Block>>,
        update_runtime_cache: bool,
        max_blocks: usize,
    ) -> Result<usize, String> {
        if blocks.is_empty() {
            return Ok(0);
        }
        if blocks.len() == 1 {
            self.persist_block_internal_arc(
                blocks.into_iter().next().expect("non-empty batch"),
                update_runtime_cache,
                self.execution_mode(),
                false,
            )?;
            return Ok(1);
        }
        if blocks.len() > max_blocks {
            return Err(format!(
                "block write-back batch supports at most {max_blocks} blocks"
            ));
        }

        self.ensure_persistence_live()?;
        let mut cached_empty = self.empty_fast_cache.lock().take();
        let cached_simple_tx = self.simple_tx_fast_cache.lock().take();
        let mut previous: Option<(u32, neo_primitives::UInt256)> = None;
        let mut all_empty_fast_candidate = true;
        // `EmptyBatchFastState::can_handle_block` declines a version-1 header that
        // carries a verification script (the canonical pipeline persists the
        // `last_header_with_script` pointer for it), and `can_handle_height_range`
        // does not cover that per-header rule. Scan the headers up front, while
        // `blocks` is still a slice, so commit-only raw ledger staging is never
        // armed for a batch that would fall back mid-run.
        let mut all_empty_fast_headers_stagable = true;
        for block in &blocks {
            let hash = block.hash();
            if let Some((previous_index, previous_hash)) = previous
                && (block.index() != previous_index.saturating_add(1)
                    || *block.header.prev_hash() != previous_hash)
            {
                return Err("block write-back batch requires contiguous block hashes".to_string());
            }
            all_empty_fast_candidate &= block.transactions.is_empty() && block.index() > 0;
            all_empty_fast_headers_stagable &= !(block.header.version() == 1
                && !block.header.witness.verification_script().is_empty());
            previous = Some((block.index(), hash));
        }

        let context = self.context();
        let execution_mode = self.execution_mode();
        if self.state_commit_handlers().is_some_and(|h| {
            h.needs_sync_root_on_commit(Some(
                context.as_ref() as &dyn crate::state_service::StateCommitContext
            ))
        }) {
            let mut persisted = 0usize;
            for block in blocks {
                self.persist_block_internal_arc(
                    block,
                    update_runtime_cache,
                    execution_mode,
                    false,
                )?;
                persisted += 1;
            }
            return Ok(persisted);
        }
        let batch_recorder = Arc::new(ExecutionRecorder::with_event_bus(
            context.event_bus().clone(),
        ));
        let batch_participants = self.commit_participants(Arc::clone(&batch_recorder))?;
        let native_engine_pool = Arc::clone(&self.native_engine_pool);
        let profiling_enabled = self
            .execution_stats
            .profiling_enabled
            .load(Ordering::Relaxed);
        let parallel_enabled =
            self.is_parallel_execution_enabled() || self.is_block_stm_execution_enabled();
        let commit_profiler = profiling_enabled
            .then(|| Arc::clone(&self.execution_stats) as Arc<dyn StoreCommitProfiler>);
        let count = blocks.len();
        let max_height = blocks.last().map_or(0, |b| b.index());
        let store = SystemSnapshotStore::for_block_batch(self.store(), commit_profiler, count);
        let initial_store_generation = self.store().state_generation();
        let execution_mode = self.execution_mode();
        let fast_sync = context.is_fast_sync_mode();
        let collect_state_reads = self.state_reads.is_enabled();
        let batch_heights: Vec<u32> = blocks.iter().map(|b| b.index()).collect();
        let mut batch_empty_heights = Vec::new();
        let mut batch_read_heights = Vec::new();
        for block in &blocks {
            if block.transactions.is_empty() || block.index() == 0 {
                batch_empty_heights.push(block.index());
            } else {
                batch_read_heights.push(block.index());
            }
        }
        let batch_min_height = batch_heights.first().copied().unwrap_or(0);
        let needs_executed = batch_recorder.has_event_subscribers()
            || batch_participants.iter().any(|participant| {
                (!fast_sync || participant.run_during_fast_sync())
                    && participant.needs_execution_receipts()
            });
        // Receipt consumers no longer decline the fast paths: the batch fast
        // paths synthesise the canonical receipts and publish them to
        // `batch_recorder` before the participants precommit. `needs_executed`
        // now only selects the branch that actually runs the handlers.
        // Empty blocks (`index > 0 && transactions.is_empty()`) always have an
        // empty `state_reads` set (`reads: []`), so `EmptyBatchFastState` stays
        // enabled even when `collect_state_reads` is active.
        let allow_empty_fast_path = !profiling_enabled && execution_mode != ExecutionMode::Verify;
        let allow_simple_tx_fast_path = !profiling_enabled && execution_mode == ExecutionMode::Auto;
        let participants_require_ledger = batch_participants.iter().any(|participant| {
            (!fast_sync || participant.run_during_fast_sync())
                && participant.requires_ledger_writes_visible_in_snapshot()
        });
        let participants_need_runtime_cache = batch_participants
            .iter()
            .any(|participant| participant.needs_runtime_block_cache_on_commit());
        let defer_runtime_cache = update_runtime_cache
            && (batch_participants.is_empty() || !participants_need_runtime_cache);
        let mut deferred_runtime_blocks: Vec<(UInt256, neo_protocol::payloads::Block)> =
            if update_runtime_cache {
                Vec::with_capacity(count)
            } else {
                Vec::new()
            };
        let post_commit_observers = { context.committed_handlers.read().clone() };
        let has_active_committing = {
            let committing = context.committing_handlers.read();
            committing
                .iter()
                .any(|handler| !fast_sync || handler.run_during_fast_sync())
        };
        let mut deferred_observer_blocks: Vec<Arc<Block>> =
            if !has_active_committing && !post_commit_observers.is_empty() {
                Vec::with_capacity(count)
            } else {
                Vec::new()
            };
        let sole_state_handlers = self.sole_state_service_handlers(&context);
        let sole_state_store = sole_state_handlers
            .as_ref()
            .and_then(|_| context.state_store_typed().ok().flatten());
        let sole_state_post_observers: Vec<
            Arc<dyn crate::events::handlers::CommittedHandler + Send + Sync>,
        > = if let Some(ref handlers) = sole_state_handlers {
            let state_ptr = Arc::as_ptr(handlers).cast::<()>();
            post_commit_observers
                .iter()
                .filter(|h| Arc::as_ptr(h).cast::<()>() != state_ptr)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let mut deferred_sole_state_blocks: Vec<Arc<Block>> =
            if !sole_state_post_observers.is_empty() {
                Vec::with_capacity(count)
            } else {
                Vec::new()
            };
        // Participants passed to fallback blocks when post-commit observers are
        // deferred until after `store.finish_block_batch()`, preserving strict
        // ascending block order and preventing pre-commit observer notifications.
        let fallback_participants: Vec<Arc<dyn CommitParticipant>> =
            if !has_active_committing && !post_commit_observers.is_empty() {
                Vec::new()
            } else if !sole_state_post_observers.is_empty()
                && let Some(ref handlers) = sole_state_handlers
            {
                self.commit_participants_excluding_observers(
                    Arc::clone(&batch_recorder),
                    Some(handlers),
                )?
            } else {
                batch_participants.clone()
            };
        let mut fast_state: Option<EmptyBatchFastState> = None;
        let mut last_empty_fast_block: Option<(u32, UInt256)> = None;
        let mut simple_fast_state: Option<SimpleTxFastState> = if allow_simple_tx_fast_path {
            cached_simple_tx
                .filter(|cache| {
                    blocks
                        .first()
                        .is_some_and(|first| cache.matches(first, initial_store_generation))
                })
                .map(SingleSimpleTxFastCache::into_state)
        } else {
            None
        };
        let mut last_simple_fast_block: Option<(u32, UInt256)> = None;
        let mut empty_ran_since_simple = false;
        let mut simple_ran_since_empty = false;
        let mut raw_ledger_for_empty_batch = false;
        let mut staged: Vec<usize> = Vec::with_capacity(batch_participants.len());
        let mut state_advanced = false;
        let state_handlers = self.state_commit_handlers();

        let result = (|| {
            let physical_batch_guard = if state_handlers
                .as_ref()
                .is_some_and(|h| h.is_async_pipeline_enabled())
            {
                PhysicalBatchGuard::enter(None)
            } else {
                PhysicalBatchGuard::enter(context.state_store().ok().flatten())
            };
            let flat_history_guard =
                FlatHistoryBatchGuard::enter(state_handlers.clone(), !fast_sync);
            let async_batch_guard = AsyncStateRootBatchGuard::enter(state_handlers);
            let (staged_state_root, retained_empty_state, retained_simple_state) = {
                let batch_cumulative = store.block_batch().map(|b| b.cumulative_snapshot());
                let mut state_root_session: Option<
                    crate::state_service::StateRootBatchSession<'_, '_>,
                > = if let (Some(handlers), Some(cumulative), Some(first_block)) = (
                    sole_state_handlers.as_ref(),
                    batch_cumulative.as_deref(),
                    blocks.first(),
                ) {
                    handlers.try_begin_batch_session(
                        cumulative,
                        sole_state_store.clone(),
                        first_block.index(),
                    )
                } else {
                    None
                };
                let sole_async_handlers = sole_state_handlers
                    .as_ref()
                    .filter(|h| state_root_session.is_none() && h.is_async_pipeline_enabled());
                let sole_async_need_reverse =
                    sole_async_handlers.is_some_and(|h| h.async_needs_reverse_changes());
                for (idx, block) in blocks.into_iter().enumerate() {
                    if allow_empty_fast_path
                        && block.transactions.is_empty()
                        && block.index() > 0
                        && let Some(batch) = store.block_batch()
                    {
                        if let Some(st) = simple_fast_state.as_mut() {
                            st.flush_deferred_writes(&batch.cumulative_snapshot(), false)?;
                        }
                        if simple_ran_since_empty {
                            if let Some(st) = fast_state.as_mut() {
                                if st.can_reuse_for_range(block.index(), max_height) {
                                    st.invalidate_cached_gas_and_voter_state();
                                } else {
                                    fast_state = None;
                                }
                            }
                            simple_ran_since_empty = false;
                        }
                        if fast_state.is_none() {
                            fast_state = cached_empty
                                .take()
                                .filter(|cache| {
                                    idx == 0
                                        && cache.matches_for_batch(
                                            &block,
                                            max_height,
                                            initial_store_generation,
                                        )
                                })
                                .map(SingleEmptyFastCache::into_state)
                                .or_else(|| {
                                    EmptyBatchFastState::try_init(
                                        &batch.cumulative_snapshot(),
                                        context.settings(),
                                        block.index(),
                                        max_height,
                                    )
                                });
                            if let Some(state) = fast_state.as_ref() {
                                // Commit-only raw ledger staging is irreversible: once
                                // the first block stages its ledger entries commit-only a
                                // later decline can no longer fall back to the canonical
                                // pipeline. When receipt consumers force the
                                // `apply_block_writes_with_receipts` branch, prove up front
                                // that no block in the range can decline; otherwise keep
                                // the wrapped (readable) ledger writes so a decline still
                                // falls back safely. `all_empty_fast_headers_stagable`
                                // covers the per-header version-1/verification-script rule
                                // that `can_handle_height_range` cannot see.
                                raw_ledger_for_empty_batch = !participants_require_ledger
                                    && all_empty_fast_candidate
                                    && idx == 0
                                    && state.can_handle_height_range(block.index(), max_height)
                                    && (!needs_executed
                                        || (all_empty_fast_headers_stagable
                                            && state.can_prepare_range_without_decline(
                                                &batch.cumulative_snapshot(),
                                                block.index(),
                                                max_height,
                                            )));
                            }
                        }
                        if let Some(state) = fast_state.as_mut()
                            && state.can_handle_block(&block)
                        {
                            let block_hash = block.hash();
                            if !has_active_committing && !needs_executed {
                                let cumulative = batch.cumulative_snapshot();
                                if state.apply_block_deferred(
                                    &cumulative,
                                    &block,
                                    &block_hash,
                                    count - idx,
                                )? {
                                    batch.record_direct_committed_block();
                                    if parallel_enabled {
                                        self.execution_stats.record_serial_fallback();
                                    }
                                    let block_idx = block.index();
                                    if !post_commit_observers.is_empty() {
                                        deferred_observer_blocks.push(Arc::clone(&block));
                                    }
                                    if update_runtime_cache {
                                        deferred_runtime_blocks
                                            .push((block_hash, unwrap_or_clone_block(block)));
                                    }
                                    last_empty_fast_block = Some((block_idx, block_hash));
                                    last_simple_fast_block = None;
                                    empty_ran_since_simple = true;
                                    continue;
                                }
                            } else if let (Some(_), Some(cumulative)) =
                                (sole_state_handlers.as_ref(), batch_cumulative.as_deref())
                            {
                                if needs_executed {
                                    // The session/async branches commit directly and never run
                                    // the committing handlers, so hand the state-root session
                                    // off and let the logical-snapshot branch below serve the
                                    // receipt consumers. Any earlier fallback block that
                                    // advanced the session already set `state_advanced`; an
                                    // unused 0-block session restores in-memory scratch only
                                    // and must not arm `poison_persistence` before block 0
                                    // commits.
                                    state.flush_deferred_writes(cumulative, false)?;
                                    if let Some(session) = state_root_session.take() {
                                        session
                                            .finish_for_handoff()
                                            .map_err(|error| error.to_string())?;
                                    }
                                } else if let Some(session) = state_root_session.as_mut() {
                                    if state.apply_block_for_state_root_session(
                                        cumulative,
                                        session,
                                        &block,
                                        &block_hash,
                                        count - idx,
                                    )? {
                                        batch.record_direct_committed_block();
                                        if parallel_enabled {
                                            self.execution_stats.record_serial_fallback();
                                        }
                                        let block_idx = block.index();
                                        if !sole_state_post_observers.is_empty() {
                                            deferred_sole_state_blocks.push(Arc::clone(&block));
                                        }
                                        if update_runtime_cache {
                                            deferred_runtime_blocks
                                                .push((block_hash, unwrap_or_clone_block(block)));
                                        }
                                        last_empty_fast_block = Some((block_idx, block_hash));
                                        last_simple_fast_block = None;
                                        empty_ran_since_simple = true;
                                        continue;
                                    }
                                    // Concurrent validated root or conflict detected: flush deferred
                                    // writes and hand off cleanly to standard per-block commit.
                                    state.flush_deferred_writes(cumulative, false)?;
                                    if let Some(session) = state_root_session.take() {
                                        session
                                            .finish_for_handoff()
                                            .map_err(|error| error.to_string())?;
                                        state_advanced = true;
                                    }
                                } else if let Some(handlers) = sole_async_handlers {
                                    if state.apply_block_for_async_pipeline(
                                        cumulative,
                                        handlers,
                                        sole_async_need_reverse,
                                        &block,
                                        &block_hash,
                                        count - idx,
                                    )? {
                                        batch.record_direct_committed_block();
                                        if parallel_enabled {
                                            self.execution_stats.record_serial_fallback();
                                        }
                                        let block_idx = block.index();
                                        if !sole_state_post_observers.is_empty() {
                                            deferred_sole_state_blocks.push(Arc::clone(&block));
                                        }
                                        if update_runtime_cache {
                                            deferred_runtime_blocks
                                                .push((block_hash, unwrap_or_clone_block(block)));
                                        }
                                        last_empty_fast_block = Some((block_idx, block_hash));
                                        last_simple_fast_block = None;
                                        empty_ran_since_simple = true;
                                        state_advanced = true;
                                        continue;
                                    }
                                    state.flush_deferred_writes(cumulative, false)?;
                                }
                                let block_snapshot = batch.open_logical_snapshot();
                                if let Some(receipts) = state.apply_block_writes_with_receipts(
                                    &block_snapshot,
                                    &block,
                                    &block_hash,
                                    needs_executed,
                                    raw_ledger_for_empty_batch,
                                    raw_ledger_for_empty_batch,
                                )? {
                                    let published = !receipts.is_empty();
                                    if published {
                                        // A canonical fallback block earlier in this batch may
                                        // have left its executions behind; participants read the
                                        // recorder at precommit.
                                        batch_recorder.reset_for_next_block();
                                        for executed in receipts {
                                            batch_recorder.publish(executed);
                                        }
                                    }
                                    let block_idx = block.index();
                                    let deferred_post_block = (!has_active_committing
                                        && !post_commit_observers.is_empty())
                                    .then(|| Arc::clone(&block));
                                    let deferred_sole_block = (deferred_post_block.is_none()
                                        && !sole_state_post_observers.is_empty())
                                    .then(|| Arc::clone(&block));
                                    self.commit_fast_batch_logical_block(
                                        &context,
                                        batch.as_ref(),
                                        &block_snapshot,
                                        unwrap_or_clone_block(block),
                                        block_hash,
                                        &fallback_participants,
                                        &mut staged,
                                        fast_sync,
                                        update_runtime_cache,
                                        defer_runtime_cache,
                                        parallel_enabled,
                                        &mut deferred_runtime_blocks,
                                        &mut state_advanced,
                                    )?;
                                    if let Some(obs_block) = deferred_post_block {
                                        deferred_observer_blocks.push(obs_block);
                                    }
                                    if let Some(obs_block) = deferred_sole_block {
                                        deferred_sole_state_blocks.push(obs_block);
                                    }
                                    if published {
                                        batch_recorder.reset_for_next_block();
                                    }
                                    last_empty_fast_block = Some((block_idx, block_hash));
                                    last_simple_fast_block = None;
                                    empty_ran_since_simple = true;
                                    state_advanced = true;
                                    continue;
                                } else if raw_ledger_for_empty_batch && state_advanced {
                                    return Err(
                                    "empty-block fast batch unexpectedly fell back after staging commit-only ledger entries"
                                        .to_string(),
                                );
                                }
                            } else {
                                let block_snapshot = batch.open_logical_snapshot();
                                if let Some(receipts) = state.apply_block_writes_with_receipts(
                                    &block_snapshot,
                                    &block,
                                    &block_hash,
                                    needs_executed,
                                    raw_ledger_for_empty_batch,
                                    raw_ledger_for_empty_batch,
                                )? {
                                    let published = !receipts.is_empty();
                                    if published {
                                        // A canonical fallback block earlier in this batch may
                                        // have left its executions behind; participants read the
                                        // recorder at precommit.
                                        batch_recorder.reset_for_next_block();
                                        for executed in receipts {
                                            batch_recorder.publish(executed);
                                        }
                                    }
                                    let block_idx = block.index();
                                    let deferred_post_block = (!has_active_committing
                                        && !post_commit_observers.is_empty())
                                    .then(|| Arc::clone(&block));
                                    let deferred_sole_block = (deferred_post_block.is_none()
                                        && !sole_state_post_observers.is_empty())
                                    .then(|| Arc::clone(&block));
                                    self.commit_fast_batch_logical_block(
                                        &context,
                                        batch.as_ref(),
                                        &block_snapshot,
                                        unwrap_or_clone_block(block),
                                        block_hash,
                                        &fallback_participants,
                                        &mut staged,
                                        fast_sync,
                                        update_runtime_cache,
                                        defer_runtime_cache,
                                        parallel_enabled,
                                        &mut deferred_runtime_blocks,
                                        &mut state_advanced,
                                    )?;
                                    if let Some(obs_block) = deferred_post_block {
                                        deferred_observer_blocks.push(obs_block);
                                    }
                                    if let Some(obs_block) = deferred_sole_block {
                                        deferred_sole_state_blocks.push(obs_block);
                                    }
                                    if published {
                                        batch_recorder.reset_for_next_block();
                                    }
                                    last_empty_fast_block = Some((block_idx, block_hash));
                                    last_simple_fast_block = None;
                                    empty_ran_since_simple = true;
                                    state_advanced = true;
                                    continue;
                                } else if raw_ledger_for_empty_batch && state_advanced {
                                    return Err(
                                    "empty-block fast batch unexpectedly fell back after staging commit-only ledger entries"
                                        .to_string(),
                                );
                                }
                            }
                        }
                    } else if allow_simple_tx_fast_path
                        && !block.transactions.is_empty()
                        && block.index() > 0
                        && SimpleTxFastState::is_block_script_candidate(&block)
                        && let Some(batch) = store.block_batch()
                    {
                        last_empty_fast_block = None;
                        let cumulative = batch.cumulative_snapshot();
                        if let Some(st) = fast_state.as_mut() {
                            st.flush_deferred_writes(&cumulative, false)?;
                        }
                        if empty_ran_since_simple {
                            if let Some(st) = simple_fast_state.as_mut() {
                                let reusable = st.can_reuse_at_height(block.index())
                                    && st.invalidate_cached_gas_and_voter_state(&cumulative);
                                if !reusable {
                                    simple_fast_state = None;
                                }
                            }
                            empty_ran_since_simple = false;
                        }
                        if simple_fast_state.is_none() {
                            simple_fast_state = SimpleTxFastState::try_init(
                                &cumulative,
                                &context.settings(),
                                &self.native_services,
                                &self.native_method_cache,
                                block.index(),
                            )?;
                        }
                        if let Some(state) = simple_fast_state.as_mut() {
                            let block_hash = block.hash();
                            let block_idx = block.index();
                            let tx_count = block.transactions.len();
                            let parallel_started = parallel_enabled.then(std::time::Instant::now);
                            let sr_collector = collect_state_reads
                                .then(|| self.state_reads.begin_block(block_idx));
                            if !has_active_committing && !needs_executed {
                                if state.apply_block_deferred(
                                    &cumulative,
                                    &self.native_services,
                                    &block,
                                    &block_hash,
                                    self.execution_stats.as_ref(),
                                    sr_collector.as_deref(),
                                )? {
                                    batch.record_direct_committed_block();
                                    if let Some(started) = parallel_started {
                                        self.record_fast_parallel_stats(
                                            tx_count,
                                            state.last_block_parallel_conflicts(),
                                            started.elapsed(),
                                        );
                                    }
                                    if !post_commit_observers.is_empty() {
                                        deferred_observer_blocks.push(Arc::clone(&block));
                                    }
                                    if update_runtime_cache {
                                        deferred_runtime_blocks
                                            .push((block_hash, unwrap_or_clone_block(block)));
                                    }
                                    last_simple_fast_block = Some((block_idx, block_hash));
                                    simple_ran_since_empty = true;
                                    continue;
                                }
                            } else if !needs_executed
                                && let Some(session) = state_root_session.as_mut()
                            {
                                if state.apply_block_for_state_root_session(
                                    &cumulative,
                                    &self.native_services,
                                    session,
                                    &block,
                                    &block_hash,
                                    self.execution_stats.as_ref(),
                                    sr_collector.as_deref(),
                                )? {
                                    batch.record_direct_committed_block();
                                    if let Some(started) = parallel_started {
                                        self.record_fast_parallel_stats(
                                            tx_count,
                                            state.last_block_parallel_conflicts(),
                                            started.elapsed(),
                                        );
                                    }
                                    if !sole_state_post_observers.is_empty() {
                                        deferred_sole_state_blocks.push(Arc::clone(&block));
                                    }
                                    if update_runtime_cache {
                                        deferred_runtime_blocks
                                            .push((block_hash, unwrap_or_clone_block(block)));
                                    }
                                    last_simple_fast_block = Some((block_idx, block_hash));
                                    simple_ran_since_empty = true;
                                    continue;
                                }
                                // Keep `state_root_session` open for the fallback contract block below
                                // if this tx only declined SimpleTxFastState eligibility.
                                state.flush_deferred_writes(&cumulative, false)?;
                            } else if !needs_executed && let Some(handlers) = sole_async_handlers {
                                if state.apply_block_for_async_pipeline(
                                    &cumulative,
                                    &self.native_services,
                                    handlers,
                                    sole_async_need_reverse,
                                    &block,
                                    &block_hash,
                                    self.execution_stats.as_ref(),
                                    sr_collector.as_deref(),
                                )? {
                                    batch.record_direct_committed_block();
                                    if let Some(started) = parallel_started {
                                        self.record_fast_parallel_stats(
                                            tx_count,
                                            state.last_block_parallel_conflicts(),
                                            started.elapsed(),
                                        );
                                    }
                                    if !sole_state_post_observers.is_empty() {
                                        deferred_sole_state_blocks.push(Arc::clone(&block));
                                    }
                                    if update_runtime_cache {
                                        deferred_runtime_blocks
                                            .push((block_hash, unwrap_or_clone_block(block)));
                                    }
                                    last_simple_fast_block = Some((block_idx, block_hash));
                                    simple_ran_since_empty = true;
                                    state_advanced = true;
                                    continue;
                                }
                                state.flush_deferred_writes(&cumulative, false)?;
                            } else {
                                // Receipt consumers force this branch: the deferred,
                                // session and async branches commit directly without ever
                                // running the committing handlers. Hand an open state-root
                                // session off so the per-block participant precommit below
                                // owns the roots from here on. Any earlier fallback block
                                // that advanced the session already set `state_advanced`;
                                // an unused 0-block session must not arm
                                // `poison_persistence` before block 0 commits.
                                if let Some(session) = state_root_session.take() {
                                    state.flush_deferred_writes(&cumulative, false)?;
                                    session
                                        .finish_for_handoff()
                                        .map_err(|error| error.to_string())?;
                                }
                                let block_snapshot = batch.open_logical_snapshot();
                                if let Some(receipts) = state.apply_block_writes_with_receipts(
                                    &block_snapshot,
                                    &self.native_services,
                                    &block,
                                    &block_hash,
                                    needs_executed,
                                    false,
                                    self.execution_stats.as_ref(),
                                    sr_collector.as_deref(),
                                )? {
                                    let published = !receipts.is_empty();
                                    if published {
                                        // A canonical fallback block earlier in this batch may
                                        // have left its executions behind; participants read the
                                        // recorder at precommit.
                                        batch_recorder.reset_for_next_block();
                                        for executed in receipts {
                                            batch_recorder.publish(executed);
                                        }
                                    }
                                    let block_idx = block.index();
                                    let conflicts = state.last_block_parallel_conflicts();
                                    let deferred_post_block = (!has_active_committing
                                        && !post_commit_observers.is_empty())
                                    .then(|| Arc::clone(&block));
                                    let deferred_sole_block = (deferred_post_block.is_none()
                                        && !sole_state_post_observers.is_empty())
                                    .then(|| Arc::clone(&block));
                                    self.commit_fast_batch_logical_block(
                                        &context,
                                        batch.as_ref(),
                                        &block_snapshot,
                                        unwrap_or_clone_block(block),
                                        block_hash,
                                        &fallback_participants,
                                        &mut staged,
                                        fast_sync,
                                        update_runtime_cache,
                                        defer_runtime_cache,
                                        false,
                                        &mut deferred_runtime_blocks,
                                        &mut state_advanced,
                                    )?;
                                    if let Some(obs_block) = deferred_post_block {
                                        deferred_observer_blocks.push(obs_block);
                                    }
                                    if let Some(obs_block) = deferred_sole_block {
                                        deferred_sole_state_blocks.push(obs_block);
                                    }
                                    if published {
                                        batch_recorder.reset_for_next_block();
                                    }
                                    if let Some(started) = parallel_started {
                                        self.record_fast_parallel_stats(
                                            tx_count,
                                            conflicts,
                                            started.elapsed(),
                                        );
                                    }
                                    last_simple_fast_block = Some((block_idx, block_hash));
                                    simple_ran_since_empty = true;
                                    state_advanced = true;
                                    continue;
                                }
                            }
                            if collect_state_reads {
                                self.state_reads.abort_block(block_idx);
                            }
                        }
                    }

                    last_empty_fast_block = None;
                    last_simple_fast_block = None;
                    let fallback_height = block.index();
                    if let Some(batch) = store.block_batch() {
                        let cumulative = batch.cumulative_snapshot();
                        if let Some(state) = fast_state.as_mut() {
                            state.flush_deferred_writes(&cumulative, false)?;
                        }
                        if let Some(state) = simple_fast_state.as_mut() {
                            state.flush_deferred_writes(&cumulative, false)?;
                        }
                    }
                    if !deferred_runtime_blocks.is_empty() {
                        state_advanced = true;
                        context.record_blocks_batch(std::mem::take(&mut deferred_runtime_blocks));
                    }
                    batch_recorder.reset_for_next_block();
                    let use_session_for_fallback = state_root_session
                        .as_ref()
                        .is_some_and(|session| session.can_advance_height(fallback_height));
                    if use_session_for_fallback && let Some(batch) = store.block_batch() {
                        batch.arm_logical_mpt_changes_capture();
                        let observer_block =
                            (!sole_state_post_observers.is_empty()).then(|| Arc::clone(&block));
                        self.persist_block_with_store_and_resources_arc(
                            block,
                            update_runtime_cache,
                            execution_mode,
                            &store,
                            false,
                            Some(&batch_recorder),
                            Some(&[]),
                            Some(&native_engine_pool),
                        )?;
                        state_advanced = true;
                        let captured_changes = batch.take_captured_logical_mpt_changes();
                        let session = state_root_session
                            .as_mut()
                            .expect("state_root_session checked above");
                        if !session
                            .advance_block_changes(fallback_height, &captured_changes, true)
                            .map_err(|error| error.to_string())?
                        {
                            return Err(format!(
                                "state-root batch session rejected height {fallback_height}"
                            ));
                        }
                        if let Some(obs_block) = observer_block {
                            deferred_sole_state_blocks.push(obs_block);
                        }
                    } else {
                        if let Some(session) = state_root_session.take() {
                            session
                                .finish_for_handoff()
                                .map_err(|error| error.to_string())?;
                            state_advanced = true;
                        }
                        let deferred_post_block = (!has_active_committing
                            && !post_commit_observers.is_empty())
                        .then(|| Arc::clone(&block));
                        let deferred_sole_block = (deferred_post_block.is_none()
                            && !sole_state_post_observers.is_empty())
                        .then(|| Arc::clone(&block));
                        self.persist_block_with_store_and_resources_arc(
                            block,
                            update_runtime_cache,
                            execution_mode,
                            &store,
                            false,
                            Some(&batch_recorder),
                            Some(&fallback_participants),
                            Some(&native_engine_pool),
                        )?;
                        if let Some(obs_block) = deferred_post_block {
                            deferred_observer_blocks.push(obs_block);
                        }
                        if let Some(obs_block) = deferred_sole_block {
                            deferred_sole_state_blocks.push(obs_block);
                        }
                    }
                    state_advanced = true;
                    if let Some(batch) = store.block_batch() {
                        let mask = batch.take_last_logical_native_writes_mask();
                        let next_h = fallback_height.saturating_add(1);
                        if (mask & !ALLOWED_FAST_NATIVE_MASK) != 0 {
                            fast_state = None;
                            simple_fast_state = None;
                        } else {
                            if let Some(st) = fast_state.as_mut() {
                                if st.can_reuse_for_range(next_h, max_height) {
                                    st.invalidate_cached_gas_and_voter_state();
                                } else {
                                    fast_state = None;
                                }
                            }
                            if let Some(st) = simple_fast_state.as_mut() {
                                let cumulative = batch.cumulative_snapshot();
                                let reusable = st.can_reuse_at_height(next_h)
                                    && st.invalidate_cached_gas_and_voter_state(&cumulative);
                                if !reusable {
                                    simple_fast_state = None;
                                }
                            }
                        }
                    } else {
                        fast_state = None;
                        simple_fast_state = None;
                    }
                    empty_ran_since_simple = false;
                    simple_ran_since_empty = false;
                }
                let mut retained_empty_state = None;
                if let Some(mut state) = fast_state.take()
                    && let Some(batch) = store.block_batch()
                {
                    if state_root_session.is_some()
                        || sole_async_handlers.is_some()
                        || !has_active_committing
                    {
                        state.flush_deferred_writes(&batch.cumulative_snapshot(), true)?;
                    } else if raw_ledger_for_empty_batch {
                        state.flush_deferred_current_block(&batch.cumulative_snapshot())?;
                    } else {
                        state.flush_deferred_writes(&batch.cumulative_snapshot(), true)?;
                    }
                    if state.is_clean_for_reuse()
                        && let Some((last_height, last_hash)) = last_empty_fast_block
                        && last_height == max_height
                    {
                        retained_empty_state = Some(SingleEmptyFastCache::from_state(
                            state,
                            last_height,
                            last_hash,
                            0,
                        ));
                    }
                }
                let mut retained_simple_state = None;
                if let Some(mut state) = simple_fast_state.take()
                    && let Some(batch) = store.block_batch()
                {
                    state.flush_deferred_writes(
                        &batch.cumulative_snapshot(),
                        !participants_require_ledger,
                    )?;
                    if !state.has_deferred_writes()
                        && let Some((last_height, last_hash)) = last_simple_fast_block
                        && last_height == max_height
                    {
                        retained_simple_state = Some(SingleSimpleTxFastCache::from_state(
                            state,
                            last_height,
                            last_hash,
                            0,
                        ));
                    }
                }
                let staged_state_root = state_root_session
                    .take()
                    .map(|session| {
                        session
                            .stage_and_detach()
                            .map_err(|error| error.to_string())
                    })
                    .transpose()?;
                (
                    staged_state_root,
                    retained_empty_state,
                    retained_simple_state,
                )
            };
            store.finish_block_batch()?;
            physical_batch_guard.commit();
            if let Some(staged_root) = staged_state_root {
                staged_root.commit();
            }
            flat_history_guard.commit();
            async_batch_guard.commit()?;
            if let Some(mut retained) = retained_empty_state {
                retained.set_store_generation(self.store().state_generation());
                *self.empty_fast_cache.lock() = Some(retained);
            }
            if let Some(mut retained) = retained_simple_state {
                retained.set_store_generation(self.store().state_generation());
                *self.simple_tx_fast_cache.lock() = Some(retained);
            }
            if !update_runtime_cache {
                context.ledger_handle().record_tip(max_height);
            } else if !deferred_runtime_blocks.is_empty() {
                context.record_blocks_batch(deferred_runtime_blocks);
            }
            if collect_state_reads {
                self.state_reads.commit_batch_heights(
                    batch_read_heights.iter().copied(),
                    batch_empty_heights.iter().copied(),
                );
            }
            for block in &deferred_observer_blocks {
                for observer in &post_commit_observers {
                    observer.blockchain_committed_handler(Some(self), block.as_ref());
                }
            }
            for block in &deferred_sole_state_blocks {
                for observer in &sole_state_post_observers {
                    observer.blockchain_committed_handler(Some(self), block.as_ref());
                }
            }
            Ok(count)
        })();
        if result.is_err() {
            if collect_state_reads {
                self.state_reads.abort_range(batch_min_height, max_height);
            }
            if state_advanced {
                self.poison_persistence();
            }
        }
        result
    }

    /// Maximum number of logical blocks retained by one empty-block write-back cache.
    pub const MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS: usize = 4096;

    /// Persists a bounded run of transaction-free blocks through the canonical pipeline.
    ///
    /// Logical state, receipts and state roots are produced for every height, while
    /// physical writes are coalesced into one atomic store transaction. Any error
    /// requires discarding this `NeoSystem`: committed callbacks from earlier logical
    /// blocks may already have advanced process-local state even though the batch's
    /// physical transaction was not committed.
    ///
    /// This method enforces that requirement itself instead of leaving it to callers.
    /// Once a batch has started, the first failure poisons this instance: the
    /// process-local tip, state root and callback state may be ahead of durable
    /// storage, so every later persistence call (including this one) is rejected with
    /// a poison error until the instance is dropped and storage is reopened.
    pub fn persist_consecutive_empty_blocks_without_runtime_cache(
        &self,
        blocks: Vec<neo_protocol::payloads::Block>,
    ) -> Result<Vec<Vec<ApplicationExecuted>>, String> {
        if blocks.iter().any(|block| !block.transactions.is_empty()) {
            return Err("empty-block write-back rejected a transaction-bearing block".to_string());
        }
        self.persist_block_batch_without_runtime_cache(blocks)
    }

    /// Persists a contiguous batch of empty or transaction-bearing blocks offline
    /// (without populating online runtime caches) inside a single physical store
    /// commit transaction.
    pub fn persist_block_batch_without_runtime_cache(
        &self,
        mut blocks: Vec<neo_protocol::payloads::Block>,
    ) -> Result<Vec<Vec<ApplicationExecuted>>, String> {
        self.ensure_persistence_live()?;
        self.invalidate_fast_block_caches();
        if !(2..=Self::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS).contains(&blocks.len()) {
            return Err(format!(
                "block batch write-back requires 2..={} blocks",
                Self::MAX_EMPTY_BLOCK_WRITE_BACK_BLOCKS
            ));
        }
        let mut previous: Option<(u32, neo_primitives::UInt256)> = None;
        for block in &mut blocks {
            if let Some((previous_index, previous_hash)) = previous
                && (previous_index.checked_add(1) != Some(block.index())
                    || block.prev_hash() != &previous_hash)
            {
                return Err("block batch write-back requires contiguous block hashes".to_string());
            }
            previous = Some((block.index(), block.hash()));
        }

        let context = self.context();
        let collect_state_reads = self.state_reads.is_enabled();
        let batch_heights: Vec<u32> = blocks
            .iter()
            .map(neo_execution::ledger::Block::index)
            .collect();
        let mut batch_empty_heights = Vec::new();
        let mut batch_read_heights = Vec::new();
        for block in &blocks {
            if block.transactions.is_empty() || block.index() == 0 {
                batch_empty_heights.push(block.index());
            } else {
                batch_read_heights.push(block.index());
            }
        }
        let batch_min_height = batch_heights.first().copied().unwrap_or(0);
        let batch_max_height = batch_heights.last().copied().unwrap_or(0);
        let batch_recorder = Arc::new(ExecutionRecorder::with_event_bus(
            context.event_bus().clone(),
        ));
        let batch_participants = self.commit_participants(Arc::clone(&batch_recorder))?;
        let native_engine_pool = Arc::clone(&self.native_engine_pool);
        let commit_profiler = self
            .execution_stats
            .profiling_enabled
            .load(Ordering::Relaxed)
            .then(|| Arc::clone(&self.execution_stats) as Arc<dyn StoreCommitProfiler>);
        let store =
            SystemSnapshotStore::for_block_batch(self.store(), commit_profiler, blocks.len());
        let execution_mode = self.execution_mode();
        if self
            .state_commit_handlers()
            .is_some_and(|h| h.needs_sync_root_on_commit(Some(context.as_ref())))
        {
            let mut executions = Vec::with_capacity(blocks.len());
            for block in blocks {
                executions.push(self.persist_block_internal(block, false, execution_mode, true)?);
            }
            return Ok(executions);
        }
        // Every step below may advance process-local state before the batch's
        // physical commit, so any failure must poison this instance.
        let result = (|| {
            let state_handlers = self.state_commit_handlers();
            let physical_batch_guard = if state_handlers
                .as_ref()
                .is_some_and(|h| h.is_async_pipeline_enabled())
            {
                PhysicalBatchGuard::enter(None)
            } else {
                PhysicalBatchGuard::enter(context.state_store().ok().flatten())
            };
            let flat_history_guard =
                FlatHistoryBatchGuard::enter(state_handlers.clone(), !context.is_fast_sync_mode());
            let async_batch_guard = AsyncStateRootBatchGuard::enter(state_handlers);
            let mut executions = Vec::with_capacity(blocks.len());
            for block in blocks {
                batch_recorder.reset_for_next_block();
                executions.push(self.persist_block_with_store_and_resources(
                    block,
                    false,
                    execution_mode,
                    &store,
                    true,
                    Some(&batch_recorder),
                    Some(&batch_participants),
                    Some(&native_engine_pool),
                )?);
            }
            store.finish_block_batch()?;
            physical_batch_guard.commit();
            flat_history_guard.commit();
            async_batch_guard.commit()?;
            if collect_state_reads {
                self.state_reads.commit_batch_heights(
                    batch_read_heights.iter().copied(),
                    batch_empty_heights.iter().copied(),
                );
            }
            Ok(executions)
        })();
        if result.is_err() {
            if collect_state_reads {
                self.state_reads
                    .abort_range(batch_min_height, batch_max_height);
            }
            self.poison_persistence();
        }
        result
    }

    pub(super) fn persist_block_internal(
        &self,
        block: Block,
        update_runtime_cache: bool,
        execution_mode: ExecutionMode,
        capture_receipts: bool,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        self.persist_block_internal_arc(
            Arc::new(block),
            update_runtime_cache,
            execution_mode,
            capture_receipts,
        )
    }

    fn persist_block_internal_arc(
        &self,
        mut block: Arc<Block>,
        update_runtime_cache: bool,
        execution_mode: ExecutionMode,
        capture_receipts: bool,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        self.ensure_persistence_live()?;
        let profiling_enabled = self
            .execution_stats
            .profiling_enabled
            .load(Ordering::Relaxed);
        let collect_state_reads = self.state_reads.is_enabled();
        if !profiling_enabled
            && execution_mode != ExecutionMode::Verify
            && block.transactions.is_empty()
            && block.index() > 0
        {
            let block_height = block.index();
            match self.try_persist_single_empty_fast(
                unwrap_or_clone_block(block),
                update_runtime_cache,
                capture_receipts,
            )? {
                Ok(receipts) => {
                    if collect_state_reads {
                        self.state_reads
                            .commit_empty_blocks(std::iter::once(block_height));
                    }
                    return Ok(receipts);
                }
                Err(returned_block) => {
                    block = Arc::new(returned_block);
                }
            }
        } else if !profiling_enabled
            && execution_mode == ExecutionMode::Auto
            && !block.transactions.is_empty()
            && block.index() > 0
            && SimpleTxFastState::is_block_script_candidate(&block)
        {
            let block_height = block.index();
            match self.try_persist_single_simple_tx_fast(
                unwrap_or_clone_block(block),
                update_runtime_cache,
                capture_receipts,
                collect_state_reads,
            )? {
                Ok(receipts) => {
                    if collect_state_reads {
                        self.state_reads
                            .commit_blocks(std::iter::once(block_height));
                    }
                    return Ok(receipts);
                }
                Err(returned_block) => {
                    block = Arc::new(returned_block);
                }
            }
        }
        self.invalidate_fast_block_caches();
        let commit_profiler = profiling_enabled
            .then(|| Arc::clone(&self.execution_stats) as Arc<dyn StoreCommitProfiler>);
        let store = SystemSnapshotStore::new(self.store(), commit_profiler);
        let block_height = block.index();
        let block_tracks_reads = block_height > 0 && !block.transactions.is_empty();
        let result = self.persist_block_with_store_and_resources_arc(
            block,
            update_runtime_cache,
            execution_mode,
            &store,
            capture_receipts,
            None,
            None,
            Some(&self.native_engine_pool),
        );
        if collect_state_reads {
            if result.is_ok() {
                if block_tracks_reads {
                    self.state_reads
                        .commit_blocks(std::iter::once(block_height));
                } else {
                    self.state_reads
                        .commit_empty_blocks(std::iter::once(block_height));
                }
            } else {
                self.state_reads.abort_block(block_height);
            }
        }
        result
    }

    #[inline]
    fn invalidate_fast_block_caches(&self) {
        self.empty_fast_cache.lock().take();
        self.simple_tx_fast_cache.lock().take();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn commit_fast_batch_logical_block(
        &self,
        context: &Arc<NeoSystemContext>,
        batch: &super::write_back::BlockWriteBack,
        block_snapshot: &Arc<PersistenceDataCache>,
        block: Block,
        block_hash: UInt256,
        batch_participants: &[Arc<dyn CommitParticipant>],
        staged: &mut Vec<usize>,
        fast_sync: bool,
        update_runtime_cache: bool,
        defer_runtime_cache: bool,
        parallel_enabled: bool,
        deferred_runtime_blocks: &mut Vec<(UInt256, neo_protocol::payloads::Block)>,
        state_advanced: &mut bool,
    ) -> Result<(), String> {
        if update_runtime_cache && !defer_runtime_cache && !deferred_runtime_blocks.is_empty() {
            *state_advanced = true;
            context.record_blocks_batch(std::mem::take(deferred_runtime_blocks));
        }
        let stage = StageContext {
            block: &block,
            snapshot: block_snapshot,
            receipts: &[],
            fast_sync,
        };
        staged.clear();
        for (index, participant) in batch_participants.iter().enumerate() {
            if fast_sync && !participant.run_during_fast_sync() {
                continue;
            }
            staged.push(index);
            if let Err(message) = participant.precommit(&stage) {
                for &staged_idx in staged.iter().rev() {
                    batch_participants[staged_idx].discard(&stage);
                }
                return Err(message);
            }
        }
        if let Err(message) = batch.commit_logical_block(block_snapshot) {
            for &staged_idx in staged.iter().rev() {
                batch_participants[staged_idx].discard(&stage);
            }
            return Err(message);
        }
        let block_height = block.index();
        if !update_runtime_cache {
            context.ledger_handle().record_tip(block_height);
        } else if !defer_runtime_cache {
            *state_advanced = true;
            context
                .record_block(block.clone())
                .map_err(|error| error.to_string())?;
        }
        let commit_context = CommitContext {
            block: &block,
            fast_sync,
        };
        for participant in batch_participants {
            participant.committed(&commit_context);
        }
        tracing::debug!(
            target: "neo::events",
            %block_hash,
            block_height,
            "block received"
        );
        if parallel_enabled {
            self.execution_stats.record_serial_fallback();
        }
        if defer_runtime_cache {
            deferred_runtime_blocks.push((block_hash, block));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_single_fast_store_transaction(
        &self,
        context: &Arc<NeoSystemContext>,
        transaction: StoreTransaction,
        block: Block,
        committing: &[Arc<dyn crate::events::handlers::CommittingHandler + Send + Sync>],
        committed: &[Arc<dyn crate::events::handlers::CommittedHandler + Send + Sync>],
        receipts: &[ApplicationExecuted],
        fast_sync: bool,
        update_runtime_cache: bool,
    ) -> Result<(), String> {
        if committing.is_empty() && committed.is_empty() {
            transaction.commit().map_err(|error| error.to_string())?;
            let block_height = block.index();
            let block_hash = tracing::enabled!(target: "neo::events", tracing::Level::DEBUG)
                .then(|| block.hash());
            if update_runtime_cache {
                context
                    .record_block(block)
                    .map_err(|error| error.to_string())?;
            } else {
                context.ledger_handle().record_tip(block_height);
            }
            if let Some(block_hash) = block_hash {
                tracing::debug!(
                    target: "neo::events",
                    %block_hash,
                    block_height,
                    "block received"
                );
            }
        } else {
            let snapshot = transaction.cache().data_cache();
            for (index, handler) in committing.iter().enumerate() {
                if fast_sync && !handler.run_during_fast_sync() {
                    continue;
                }
                let handler_receipts = if handler.needs_execution_receipts() {
                    receipts
                } else {
                    &[]
                };
                if let Err(error) = handler.try_blockchain_committing_handler(
                    Some(self),
                    &block,
                    snapshot,
                    handler_receipts,
                ) {
                    for prior in committing[..=index].iter().rev() {
                        if fast_sync && !prior.run_during_fast_sync() {
                            continue;
                        }
                        let _ = prior.blockchain_rollback_handler(Some(self), &block, snapshot);
                    }
                    return Err(error.to_string());
                }
            }
            if let Err(boxed) = transaction.commit_or_keep() {
                let (tx, error) = *boxed;
                let snapshot = tx.cache().data_cache();
                for handler in committing.iter().rev() {
                    if fast_sync && !handler.run_during_fast_sync() {
                        continue;
                    }
                    let _ = handler.blockchain_rollback_handler(Some(self), &block, snapshot);
                }
                return Err(error.to_string());
            }
            let block_height = block.index();
            let block_hash = tracing::enabled!(target: "neo::events", tracing::Level::DEBUG)
                .then(|| block.hash());
            if update_runtime_cache {
                context
                    .record_block(block.clone())
                    .map_err(|error| error.to_string())?;
            } else {
                context.ledger_handle().record_tip(block_height);
            }
            for handler in committed {
                handler.blockchain_committed_handler(Some(self), &block);
            }
            if let Some(block_hash) = block_hash {
                tracing::debug!(
                    target: "neo::events",
                    %block_hash,
                    block_height,
                    "block received"
                );
            }
        }
        Ok(())
    }

    fn try_persist_single_empty_fast(
        &self,
        block: Block,
        update_runtime_cache: bool,
        capture_receipts: bool,
    ) -> Result<Result<Vec<ApplicationExecuted>, Block>, String> {
        let context = self.context();
        if context.event_bus().has_application_executed_subscribers() {
            return Ok(Err(block));
        }

        let (committing, committed) = {
            let c_in = context.committing_handlers.read();
            let c_out = context.committed_handlers.read();
            if c_in.is_empty() && c_out.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                (c_in.clone(), c_out.clone())
            }
        };
        let fast_sync = context.is_fast_sync_mode();
        // Receipt-consuming handlers no longer decline the fast path: the
        // synthesised receipts are handed to them in
        // `commit_single_fast_store_transaction`.
        let capture_receipts = capture_receipts
            || committing.iter().any(|handler| {
                (!fast_sync || handler.run_during_fast_sync()) && handler.needs_execution_receipts()
            });
        let mut cached = self.empty_fast_cache.lock().take();
        if let Some(fast_cache) = cached.as_mut() {
            if committing.is_empty() && committed.is_empty() {
                let block_hash = block.hash();
                if let Some(receipts) = fast_cache.try_apply_direct_to_store(
                    self.store().as_ref(),
                    &block,
                    &block_hash,
                    capture_receipts,
                )? {
                    let block_height = block.index();
                    if update_runtime_cache {
                        context
                            .record_block(block)
                            .map_err(|error| error.to_string())?;
                    } else {
                        context.ledger_handle().record_tip(block_height);
                    }
                    tracing::debug!(
                        target: "neo::events",
                        %block_hash,
                        block_height,
                        "block received"
                    );
                    if self.is_parallel_execution_enabled() || self.is_block_stm_execution_enabled()
                    {
                        self.execution_stats.record_serial_fallback();
                    }
                    self.simple_tx_fast_cache.lock().take();
                    *self.empty_fast_cache.lock() = cached;
                    return Ok(Ok(receipts));
                }
            } else if let Some(handlers) = self.sole_state_service_handlers(&context) {
                let state_store = context.state_store_typed().ok().flatten();
                let block_hash = block.hash();
                if let Some(receipts) = fast_cache.try_apply_direct_with_state_service(
                    self.store().as_ref(),
                    handlers.as_ref(),
                    state_store,
                    &block,
                    &block_hash,
                    capture_receipts,
                )? {
                    let state_ptr = Arc::as_ptr(&handlers).cast::<()>();
                    let has_other_committed = committed
                        .iter()
                        .any(|h| Arc::as_ptr(h).cast::<()>() != state_ptr);
                    let block_height = block.index();
                    if has_other_committed {
                        if update_runtime_cache {
                            context
                                .record_block(block.clone())
                                .map_err(|error| error.to_string())?;
                        } else {
                            context.ledger_handle().record_tip(block_height);
                        }
                        for handler in &committed {
                            if Arc::as_ptr(handler).cast::<()>() != state_ptr {
                                handler.blockchain_committed_handler(Some(self), &block);
                            }
                        }
                    } else if update_runtime_cache {
                        context
                            .record_block(block)
                            .map_err(|error| error.to_string())?;
                    } else {
                        context.ledger_handle().record_tip(block_height);
                    }
                    tracing::debug!(
                        target: "neo::events",
                        %block_hash,
                        block_height,
                        "block received"
                    );
                    if self.is_parallel_execution_enabled() || self.is_block_stm_execution_enabled()
                    {
                        self.execution_stats.record_serial_fallback();
                    }
                    self.simple_tx_fast_cache.lock().take();
                    *self.empty_fast_cache.lock() = cached;
                    return Ok(Ok(receipts));
                }
            }
        }
        let config = DataCacheConfig {
            track_reads_in_write_cache: !committing.is_empty() || !committed.is_empty(),
            enable_hot_key_cache: false,
            ..Default::default()
        };
        let snapshot = self.store().snapshot();
        let store_generation = snapshot.store().state_generation();
        let transaction = StoreTransaction::from_snapshot_with_config(snapshot, config);
        let raw_ledger_writes = !committing.iter().any(|handler| {
            (!fast_sync || handler.run_during_fast_sync())
                && handler.requires_ledger_writes_visible_in_snapshot()
        });

        let (mut fast_cache, receipts) = {
            let snapshot = transaction.cache().data_cache();
            let mut fast_cache = match cached {
                Some(cache) if cache.matches(&block, store_generation) => cache,
                _ => match SingleEmptyFastCache::try_init_for_block(
                    snapshot,
                    context.settings(),
                    &block,
                ) {
                    Some(cache) => cache,
                    None => return Ok(Err(block)),
                },
            };

            let block_hash = block.hash();
            let Some(receipts) = fast_cache.apply_block_writes_with_receipts(
                snapshot,
                &block,
                &block_hash,
                capture_receipts,
                raw_ledger_writes,
            )?
            else {
                return Ok(Err(block));
            };
            (fast_cache, receipts)
        };
        self.commit_single_fast_store_transaction(
            &context,
            transaction,
            block,
            &committing,
            &committed,
            &receipts,
            fast_sync,
            update_runtime_cache,
        )?;
        if self.is_parallel_execution_enabled() || self.is_block_stm_execution_enabled() {
            self.execution_stats.record_serial_fallback();
        }
        self.simple_tx_fast_cache.lock().take();
        fast_cache.set_store_generation(self.store().state_generation());
        *self.empty_fast_cache.lock() = Some(fast_cache);
        Ok(Ok(receipts))
    }

    fn record_fast_parallel_stats(
        &self,
        tx_count: usize,
        conflicts: u64,
        elapsed: std::time::Duration,
    ) {
        let elapsed = elapsed.max(std::time::Duration::from_nanos(1));
        if tx_count > 1 {
            self.execution_stats.record_speculative_block();
            self.execution_stats
                .record_speculative_transactions(u64::try_from(tx_count).unwrap_or(u64::MAX));
            for _ in 0..conflicts {
                self.execution_stats.record_speculative_conflict();
                self.execution_stats.record_speculative_reexecution();
            }
            self.execution_stats.record_parallel_elapsed(elapsed);
        } else {
            self.execution_stats.record_serial_fallback();
            self.execution_stats.record_serial_elapsed(elapsed);
        }
    }

    fn try_persist_single_simple_tx_fast(
        &self,
        block: Block,
        update_runtime_cache: bool,
        capture_receipts: bool,
        collect_state_reads: bool,
    ) -> Result<Result<Vec<ApplicationExecuted>, Block>, String> {
        if block.transactions.is_empty() {
            return Ok(Err(block));
        }
        let mut cached = self.simple_tx_fast_cache.lock().take();
        if cached.is_none() && !SimpleTxFastState::is_block_script_candidate(&block) {
            return Ok(Err(block));
        }
        let parallel_enabled =
            self.is_parallel_execution_enabled() || self.is_block_stm_execution_enabled();
        let parallel_started = parallel_enabled.then(std::time::Instant::now);
        let tx_count = block.transactions.len();
        let context = self.context();
        if context.event_bus().has_application_executed_subscribers() {
            *self.simple_tx_fast_cache.lock() = cached;
            return Ok(Err(block));
        }

        let (committing, committed) = {
            let c_in = context.committing_handlers.read();
            let c_out = context.committed_handlers.read();
            if c_in.is_empty() && c_out.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                (c_in.clone(), c_out.clone())
            }
        };
        let fast_sync = context.is_fast_sync_mode();
        // Receipt-consuming handlers no longer decline the fast path: the
        // synthesised receipts are handed to them in
        // `commit_single_fast_store_transaction`.
        let capture_receipts = capture_receipts
            || committing.iter().any(|handler| {
                (!fast_sync || handler.run_during_fast_sync()) && handler.needs_execution_receipts()
            });
        if !collect_state_reads
            && let Some(fast_cache) = cached.as_mut()
            && let Some(handlers) = self.sole_state_service_handlers(&context)
        {
            let state_store = context.state_store_typed().ok().flatten();
            let block_hash = block.hash();
            if let Some(receipts) = fast_cache.try_apply_direct_with_state_service(
                self.store().as_ref(),
                handlers.as_ref(),
                state_store,
                &block,
                &block_hash,
                capture_receipts,
                self.execution_stats.as_ref(),
            )? {
                let state_ptr = Arc::as_ptr(&handlers).cast::<()>();
                let has_other_committed = committed
                    .iter()
                    .any(|h| Arc::as_ptr(h).cast::<()>() != state_ptr);
                let block_height = block.index();
                if has_other_committed {
                    if update_runtime_cache {
                        context
                            .record_block(block.clone())
                            .map_err(|error| error.to_string())?;
                    } else {
                        context.ledger_handle().record_tip(block_height);
                    }
                    for handler in &committed {
                        if Arc::as_ptr(handler).cast::<()>() != state_ptr {
                            handler.blockchain_committed_handler(Some(self), &block);
                        }
                    }
                } else if update_runtime_cache {
                    context
                        .record_block(block)
                        .map_err(|error| error.to_string())?;
                } else {
                    context.ledger_handle().record_tip(block_height);
                }
                tracing::debug!(
                    target: "neo::events",
                    %block_hash,
                    block_height,
                    "block received"
                );
                let conflicts = fast_cache.last_block_parallel_conflicts();
                if let Some(started) = parallel_started {
                    self.record_fast_parallel_stats(tx_count, conflicts, started.elapsed());
                }
                self.empty_fast_cache.lock().take();
                *self.simple_tx_fast_cache.lock() = cached;
                return Ok(Ok(receipts));
            }
        }
        let config = DataCacheConfig {
            track_reads_in_write_cache: !committing.is_empty() || !committed.is_empty(),
            enable_hot_key_cache: false,
            ..Default::default()
        };
        let snapshot = self.store().snapshot();
        let store_generation = snapshot.store().state_generation();
        let transaction = StoreTransaction::from_snapshot_with_config(snapshot, config);
        let raw_ledger_writes = !committing.iter().any(|handler| {
            (!fast_sync || handler.run_during_fast_sync())
                && handler.requires_ledger_writes_visible_in_snapshot()
        });

        let (mut fast_cache, receipts) = {
            let snapshot = transaction.cache().data_cache();
            let mut fast_cache = match cached {
                Some(cache) if cache.matches(&block, store_generation) => cache,
                _ => match SingleSimpleTxFastCache::try_init_for_block(
                    snapshot,
                    &context.settings(),
                    &self.native_services,
                    &self.native_method_cache,
                    &block,
                )? {
                    Some(cache) => cache,
                    None => return Ok(Err(block)),
                },
            };

            let block_hash = block.hash();
            let sr_collector =
                collect_state_reads.then(|| self.state_reads.begin_block(block.index()));
            let Some(receipts) = fast_cache.apply_block_writes_with_receipts(
                snapshot,
                &self.native_services,
                &block,
                &block_hash,
                capture_receipts,
                raw_ledger_writes,
                self.execution_stats.as_ref(),
                sr_collector.as_deref(),
            )?
            else {
                if collect_state_reads {
                    self.state_reads.abort_block(block.index());
                }
                return Ok(Err(block));
            };
            (fast_cache, receipts)
        };
        let conflicts = fast_cache.last_block_parallel_conflicts();
        let block_height = block.index();
        if let Err(err) = self.commit_single_fast_store_transaction(
            &context,
            transaction,
            block,
            &committing,
            &committed,
            &receipts,
            fast_sync,
            update_runtime_cache,
        ) {
            if collect_state_reads {
                self.state_reads.abort_block(block_height);
            }
            return Err(err);
        }
        if let Some(started) = parallel_started {
            self.record_fast_parallel_stats(tx_count, conflicts, started.elapsed());
        }
        self.empty_fast_cache.lock().take();
        fast_cache.set_store_generation(self.store().state_generation());
        *self.simple_tx_fast_cache.lock() = Some(fast_cache);
        Ok(Ok(receipts))
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_block_with_store_and_resources(
        &self,
        block: Block,
        update_runtime_cache: bool,
        execution_mode: ExecutionMode,
        store: &SystemSnapshotStore,
        capture_receipts: bool,
        shared_recorder: Option<&Arc<ExecutionRecorder>>,
        shared_participants: Option<&[Arc<dyn CommitParticipant>]>,
        native_engine_pool: Option<&NativeEnginePool>,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        self.persist_block_with_store_and_resources_arc(
            Arc::new(block),
            update_runtime_cache,
            execution_mode,
            store,
            capture_receipts,
            shared_recorder,
            shared_participants,
            native_engine_pool,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn persist_block_with_store_and_resources_arc(
        &self,
        block: Arc<Block>,
        update_runtime_cache: bool,
        execution_mode: ExecutionMode,
        store: &SystemSnapshotStore,
        capture_receipts: bool,
        shared_recorder: Option<&Arc<ExecutionRecorder>>,
        shared_participants: Option<&[Arc<dyn CommitParticipant>]>,
        native_engine_pool: Option<&NativeEnginePool>,
    ) -> Result<Vec<ApplicationExecuted>, String> {
        let context = self.context();
        let recorder = shared_recorder.map_or_else(
            || {
                Arc::new(ExecutionRecorder::with_event_bus(
                    context.event_bus().clone(),
                ))
            },
            Arc::clone,
        );
        let owned_pool = (native_engine_pool.is_none() && block.transactions.len() >= 2)
            .then(|| Arc::new(Mutex::new(Vec::with_capacity(4))));
        let block_height = block.index();
        let collect_state_reads = self.state_reads.is_enabled();
        let track_block_reads =
            collect_state_reads && block_height > 0 && !block.transactions.is_empty();
        let state_reads_collector =
            track_block_reads.then(|| self.state_reads.begin_block(block_height));
        let engines = SystemEngineFactory {
            settings: context.settings(),
            native_services: self.native_services.clone(),
            native_method_cache: self.native_method_cache_handle(),
            native_engine_pool: native_engine_pool.cloned().or(owned_pool),
            tx_overlay_pool: Some(Arc::clone(&self.tx_overlay_pool)),
            recorder: Arc::clone(&recorder),
            execution_mode,
            stats: Arc::clone(&self.execution_stats),
            hybrid_fast_ctx: std::sync::OnceLock::new(),
            state_reads_collector,
        };
        let runtime_cache = SystemRuntimeCache {
            context: Arc::clone(&context),
        };
        let evidence = SystemEvidenceSink {
            context: Arc::clone(&context),
        };
        let owned_participants;
        let participants: &[Arc<dyn CommitParticipant>] = match shared_participants {
            Some(participants) => participants,
            None => {
                owned_participants = self.commit_participants(Arc::clone(&recorder))?;
                &owned_participants
            }
        };
        let fast_sync = context.is_fast_sync_mode();
        let needs_executed = capture_receipts
            || recorder.has_event_subscribers()
            || participants
                .iter()
                .any(|p| (!fast_sync || p.run_during_fast_sync()) && p.needs_execution_receipts());
        let options = PersistOptions {
            fast_sync,
            update_runtime_cache,
            capture_receipts: Some(needs_executed),
        };
        recorder.set_materialize_executed(needs_executed);
        if needs_executed {
            recorder.reserve_executions(block.transactions.len().saturating_add(2));
        }

        let profiling_enabled = self
            .execution_stats
            .profiling_enabled
            .load(Ordering::Relaxed);
        let profiler: Option<&dyn PersistenceProfiler> =
            profiling_enabled.then(|| self.execution_stats.as_ref() as &dyn PersistenceProfiler);
        let _empty_block_profile =
            profiler.map(|_| EmptyBlockProfileGuard::new(block.transactions.is_empty()));
        let block_stm_loop = (self.is_block_stm_execution_enabled() && !collect_state_reads)
            .then(|| super::super::BlockStmTransactionLoop::new(Arc::clone(&self.execution_stats)));
        let loop_strategy: Option<&dyn TransactionLoopStrategy> = block_stm_loop
            .as_ref()
            .map(|s| s as &dyn TransactionLoopStrategy);
        neo_execution::ledger::persist_block_with_loop_strategy_arc(
            block,
            store,
            &engines,
            &runtime_cache,
            &evidence,
            participants,
            &options,
            profiler,
            loop_strategy,
        )
        .map_err(|error| {
            // C# v3.11.2 rethrows `UnknownHardforkException` out of
            // `Blockchain.Persist`, halting the node. Poison this instance so
            // later persistence calls fail fast instead of following a chain
            // this build cannot represent.
            if error.is_unknown_hardfork_fault() {
                tracing::error!("unknown hardfork fault halts block persistence: {error}");
                self.poison_persistence();
            }
            if collect_state_reads {
                self.state_reads.abort_block(block_height);
            }
            error.to_string()
        })?;
        let executed = if capture_receipts {
            recorder.take_executions()
        } else {
            Vec::new()
        };
        Ok(executed)
    }

    /// Returns `Some(handlers)` when `StateServiceCommitHandlers` is the sole
    /// active committing participant (pure post-commit `CommittedHandler` observers
    /// such as `HardforkSentinel`, `ColdSegmentHeightTracker`, and `DeferredRelayService`
    /// run right after physical batch commit and do not block `StateRootBatchSession`).
    pub(super) fn sole_state_service_handlers(
        &self,
        context: &NeoSystemContext,
    ) -> Option<Arc<crate::state_service::StateServiceCommitHandlers>> {
        let handlers = self.state_commit_handlers()?;
        if !handlers.is_state_root_enabled()
            || handlers.profile_sink_registered()
            || handlers.has_event_sink()
        {
            return None;
        }
        if context.event_bus().has_post_persist_subscribers()
            || context
                .event_bus()
                .has_validated_root_persisted_subscribers()
        {
            return None;
        }
        let fast_sync = context.is_fast_sync_mode();
        let committing = context.committing_handlers.read();
        let active: Vec<_> = committing
            .iter()
            .filter(|h| !fast_sync || h.run_during_fast_sync())
            .collect();
        if active.len() != 1 {
            return None;
        }
        let expected_ptr = Arc::as_ptr(&handlers).cast::<()>();
        if Arc::as_ptr(active[0]).cast::<()>() != expected_ptr {
            return None;
        }
        Some(handlers)
    }

    pub(super) fn commit_participants(
        &self,
        recorder: Arc<ExecutionRecorder>,
    ) -> Result<Vec<Arc<dyn CommitParticipant>>, String> {
        let context = self.context();
        let committing = { context.committing_handlers.read().clone() };
        let committed = { context.committed_handlers.read().clone() };
        if committing.is_empty() && committed.is_empty() {
            return Ok(Vec::new());
        }
        let system = self
            .self_ref
            .lock()
            .upgrade()
            .ok_or_else(|| "NeoSystem is not available for block persistence".to_string())?;
        let mut participants = Vec::with_capacity(committing.len() + committed.len());

        for handler in committing {
            participants.push(Arc::new(CommittingParticipant {
                system: Arc::clone(&system),
                handler,
                recorder: Arc::clone(&recorder),
            }) as Arc<dyn CommitParticipant>);
        }

        for handler in committed {
            participants.push(Arc::new(CommittedParticipant {
                system: Arc::clone(&system),
                handler,
            }) as Arc<dyn CommitParticipant>);
        }

        Ok(participants)
    }

    fn commit_participants_excluding_observers(
        &self,
        recorder: Arc<ExecutionRecorder>,
        keep_committed: Option<&Arc<crate::state_service::StateServiceCommitHandlers>>,
    ) -> Result<Vec<Arc<dyn CommitParticipant>>, String> {
        let context = self.context();
        let committing = { context.committing_handlers.read().clone() };
        let committed = { context.committed_handlers.read().clone() };
        if committing.is_empty() && keep_committed.is_none() {
            return Ok(Vec::new());
        }
        let system = self
            .self_ref
            .lock()
            .upgrade()
            .ok_or_else(|| "NeoSystem is not available for block persistence".to_string())?;
        let keep_ptr = keep_committed.map(|h| Arc::as_ptr(h).cast::<()>());
        let mut participants =
            Vec::with_capacity(committing.len() + usize::from(keep_ptr.is_some()));
        for handler in committing {
            participants.push(Arc::new(CommittingParticipant {
                system: Arc::clone(&system),
                handler,
                recorder: Arc::clone(&recorder),
            }) as Arc<dyn CommitParticipant>);
        }
        if let Some(expected_ptr) = keep_ptr {
            for handler in committed {
                if Arc::as_ptr(&handler).cast::<()>() == expected_ptr {
                    participants.push(Arc::new(CommittedParticipant {
                        system: Arc::clone(&system),
                        handler,
                    }) as Arc<dyn CommitParticipant>);
                }
            }
        }
        Ok(participants)
    }
}

struct CommittingParticipant {
    system: Arc<NeoSystem>,
    handler: Arc<dyn crate::events::handlers::CommittingHandler + Send + Sync>,
    recorder: Arc<ExecutionRecorder>,
}

impl CommitParticipant for CommittingParticipant {
    fn run_during_fast_sync(&self) -> bool {
        self.handler.run_during_fast_sync()
    }

    fn needs_execution_receipts(&self) -> bool {
        self.handler.needs_execution_receipts()
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        self.handler.requires_ledger_writes_visible_in_snapshot()
    }

    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        false
    }

    fn precommit(
        &self,
        stage: &neo_execution::ledger::persistence::StageContext<'_>,
    ) -> Result<(), String> {
        if self.handler.needs_execution_receipts() {
            let executed = self.recorder.snapshot_shared();
            self.handler
                .try_blockchain_committing_handler(
                    Some(self.system.as_ref()),
                    stage.block,
                    stage.snapshot,
                    &executed,
                )
                .map_err(|error| error.to_string())
        } else {
            self.handler
                .try_blockchain_committing_handler(
                    Some(self.system.as_ref()),
                    stage.block,
                    stage.snapshot,
                    &[],
                )
                .map_err(|error| error.to_string())
        }
    }

    fn discard(&self, stage: &neo_execution::ledger::persistence::StageContext<'_>) {
        if let Err(error) = self.handler.blockchain_rollback_handler(
            Some(self.system.as_ref()),
            stage.block,
            stage.snapshot,
        ) {
            tracing::warn!(
                target: "neo::persistence",
                index = stage.block.index(),
                %error,
                "commit participant rollback failed"
            );
        }
    }

    fn committed(&self, _commit: &neo_execution::ledger::persistence::CommitContext<'_>) {}
}

struct CommittedParticipant {
    system: Arc<NeoSystem>,
    handler: Arc<dyn crate::events::handlers::CommittedHandler + Send + Sync>,
}

impl CommitParticipant for CommittedParticipant {
    fn run_during_fast_sync(&self) -> bool {
        false
    }

    fn needs_execution_receipts(&self) -> bool {
        false
    }

    fn requires_ledger_writes_visible_in_snapshot(&self) -> bool {
        false
    }

    fn needs_runtime_block_cache_on_commit(&self) -> bool {
        self.handler.needs_runtime_block_cache_on_commit()
    }

    fn precommit(
        &self,
        _stage: &neo_execution::ledger::persistence::StageContext<'_>,
    ) -> Result<(), String> {
        Ok(())
    }

    fn discard(&self, _stage: &neo_execution::ledger::persistence::StageContext<'_>) {}

    fn committed(&self, commit: &neo_execution::ledger::persistence::CommitContext<'_>) {
        self.handler
            .blockchain_committed_handler(Some(self.system.as_ref()), commit.block);
    }
}

/// Attaches or detaches the state-root timing sink that feeds MPT stage timings
/// into [`ExecutionStats`].
///
/// Observation only: the sink copies durations the commit pipeline already
/// measured and the statistics only record them while profiling is enabled.
/// Installing or removing it cannot change an execution result, consensus
/// decision, or commit ordering.
pub(crate) fn install_state_root_profile_sink(
    handlers: &crate::state_service::StateServiceCommitHandlers,
    stats: &Arc<ExecutionStats>,
    enabled: bool,
) {
    if !enabled {
        handlers.set_profile_sink(None);
        return;
    }
    let stats = Arc::clone(stats);
    let sink: crate::state_service::StateRootProfileSink = Arc::new(move |profile| {
        stats.record_state_root_profile(profile.change_extraction, profile.mpt, profile.mpt_detail);
    });
    handlers.set_profile_sink(Some(sink));
}
