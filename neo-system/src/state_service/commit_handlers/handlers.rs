use super::trie_stores::{BlockTrieNodeStore, STATE_ROOT_NODE_CACHE_CAPACITY};
use super::*;

fn capture_reverse_changes(
    snapshot: &PersistenceDataCache,
    changes: &[(Vec<u8>, Option<Vec<u8>>)],
) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let mut reverse_changes = Vec::with_capacity(changes.len());
    for (k, _) in changes {
        let sk = StorageKey::from_bytes(k);
        let prev_val = snapshot
            .try_get_backing(&sk)
            .map(|item| item.value_bytes().into_owned());
        reverse_changes.push((k.clone(), prev_val));
    }
    reverse_changes
}

pub(super) fn capture_reverse_changes_from_current(
    snapshot: &PersistenceDataCache,
    changes: &[(Vec<u8>, Option<Vec<u8>>)],
) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let mut reverse_changes = Vec::with_capacity(changes.len());
    for (k, _) in changes {
        let sk = StorageKey::from_bytes(k);
        let prev_val = snapshot
            .try_get_unobserved(&sk)
            .map(|item| item.value_bytes().into_owned());
        reverse_changes.push((k.clone(), prev_val));
    }
    reverse_changes
}

impl StateServiceCommitHandlers {
    /// Creates a new StateServiceCommitHandlers instance.
    ///
    /// # Arguments
    /// * `store_cache` - Store cache for persisting state roots and trie nodes
    /// * `state_root_enabled` - Whether to compute and track state roots
    ///
    /// # Reference
    /// C# Neo StatePlugin constructor initializes event handlers
    pub fn new(
        store_cache: Arc<StoreCache>,
        state_root_enabled: bool,
    ) -> Result<Self, StateServiceError> {
        Self::new_with_full_state(store_cache, state_root_enabled, true)
    }

    /// Creates a new `StateServiceCommitHandlers` with explicit archive (`full_state = true`)
    /// vs pruned path-addressed (`full_state = false`) MPT storage mode.
    pub fn new_with_full_state(
        store_cache: Arc<StoreCache>,
        state_root_enabled: bool,
        full_state: bool,
    ) -> Result<Self, StateServiceError> {
        let node_cache = state_root_enabled.then(|| {
            Arc::new(GlobalNodeCache::with_capacity(
                NonZeroUsize::new(STATE_ROOT_NODE_CACHE_CAPACITY)
                    .expect("state-root node cache capacity is nonzero"),
            ))
        });
        Ok(Self {
            node_store: Arc::new(TrieNodeStore {
                store_cache: store_cache.clone(),
            }),
            store_cache,
            state_root_enabled: Arc::new(AtomicBool::new(state_root_enabled)),
            full_state,
            trie_state: Arc::new(Mutex::new(TrieCommitState {
                node_cache,
                ..TrieCommitState::default()
            })),
            pending_changes: Arc::new(Mutex::new(None)),
            has_pending_changes: Arc::new(AtomicBool::new(false)),
            node_cache_enabled: Arc::new(AtomicBool::new(true)),
            event_sink: None,
            profile_sink: Arc::new(Mutex::new(None)),
            has_profile_sink: Arc::new(AtomicBool::new(false)),
            undo_ring: Arc::new(crate::state_service::undo_ring::StateUndoRing::default()),
            flat_history: Arc::new(Mutex::new(None)),
            has_flat_history: Arc::new(AtomicBool::new(false)),
            pending_undo: Arc::new(Mutex::new(None)),
            flat_history_batch_depth: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            pending_batch_flat_history: Arc::new(Mutex::new(Vec::new())),
            async_pipeline: Arc::new(Mutex::new(None)),
            has_async_pipeline: Arc::new(AtomicBool::new(false)),
            async_folds_batch_roots: Arc::new(AtomicBool::new(false)),
            async_journals_changesets: Arc::new(AtomicBool::new(false)),
            async_fast_sync_skip_journal: Arc::new(AtomicBool::new(false)),
            pending_async_work: Arc::new(Mutex::new(None)),
            async_batch_depth: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            pending_batch_async_work: Arc::new(Mutex::new(Vec::new())),
            catchup_defer_mpt: Arc::new(AtomicBool::new(false)),
            catchup_deferred_dirty: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns `true` when this handler may safely defer per-block MPT updates
    /// during deep catch-up sync and rebuild bottom-up near tip.
    ///
    /// Restricted strictly to pruned path-addressed mode (`full_state = false`)
    /// with no async worker, no durable `FlatHistoryStore`, no event sink, and
    /// no profile sink attached.
    #[inline]
    #[must_use]
    pub fn can_defer_mpt_for_catchup(&self) -> bool {
        self.is_state_root_enabled()
            && !self.full_state
            && !self.has_async_pipeline.load(Ordering::Acquire)
            && !self.has_flat_history.load(Ordering::Acquire)
            && self.event_sink.is_none()
            && !self.profile_sink_registered()
    }

    /// Enables or disables deferred MPT catch-up mode.
    ///
    /// Returns `true` if deferred mode is active after this call. Calling
    /// `set_catchup_defer_mpt(true)` on an ineligible handler (archive mode,
    /// async pipeline, sinks, or flat history) is a safe no-op returning `false`.
    pub fn set_catchup_defer_mpt(&self, defer: bool) -> bool {
        if defer && !self.can_defer_mpt_for_catchup() {
            return false;
        }
        self.catchup_defer_mpt.store(defer, Ordering::Release);
        defer
    }

    /// Returns whether per-block MPT updates are currently deferred for catch-up.
    #[inline]
    #[must_use]
    pub fn is_catchup_mpt_deferred(&self) -> bool {
        self.catchup_defer_mpt.load(Ordering::Acquire) && self.can_defer_mpt_for_catchup()
    }

    /// Returns whether at least one block skipped MPT updates under deferred catch-up.
    #[inline]
    #[must_use]
    pub fn needs_mpt_rebuild(&self) -> bool {
        self.catchup_deferred_dirty.load(Ordering::Acquire)
    }

    /// Returns the height of the most recently committed local state root, if known.
    #[must_use]
    pub fn current_root_index(&self) -> Option<u32> {
        self.trie_state.lock().current_root_index
    }

    /// Durably syncs the attached `FlatHistoryStore`, if any.
    pub fn sync_flat_history(&self) -> Result<(), StateServiceError> {
        if let Some(history) = self.flat_history() {
            history.sync_durable().map_err(|err| {
                StateServiceError::new(format!("flat history sync failed: {err}"))
            })?;
        }
        Ok(())
    }

    /// Detaches flat-history tracking and discards any pending batch records.
    pub(crate) fn detach_flat_history(&self) {
        *self.flat_history.lock() = None;
        self.has_flat_history.store(false, Ordering::Release);
        self.pending_batch_flat_history.lock().clear();
    }

    /// Begins a physical write-back batch scope that coalesces flat-history
    /// reverse-changeset records across empty and non-empty blocks until
    /// [`Self::finish_flat_history_batch`] runs.
    pub fn begin_flat_history_batch(&self) {
        let _guard = self.pending_batch_flat_history.lock();
        self.flat_history_batch_depth.fetch_add(1, Ordering::AcqRel);
    }

    /// Ends a physical write-back batch scope. When the outermost batch commits,
    /// flushes all staged flat-history records in a single `append_blocks_batch`
    /// call (using `durable = false` during fast-sync catch-up).
    pub fn finish_flat_history_batch(&self, committed: bool, durable: bool) {
        let records = {
            let mut pending = self.pending_batch_flat_history.lock();
            let depth = self.flat_history_batch_depth.load(Ordering::Acquire);
            if depth == 0 {
                return;
            }
            let next = depth - 1;
            self.flat_history_batch_depth.store(next, Ordering::Release);
            if next > 0 {
                return;
            }
            if !committed {
                pending.clear();
                return;
            }
            std::mem::take(&mut *pending)
        };
        if !records.is_empty()
            && let Some(history) = self.flat_history()
            && let Err(err) = history.append_blocks_batch(&records, durable)
        {
            if err.to_string().contains("not contiguous") {
                debug!(
                    target: "neo::state_service",
                    count = records.len(),
                    error = %err,
                    "detaching flat history store after non-contiguous height jump"
                );
                self.detach_flat_history();
            } else {
                warn!(
                    target: "neo::state_service",
                    count = records.len(),
                    error = %err,
                    "failed to append coalesced flat history reverse changesets"
                );
            }
        }
    }

    pub(super) fn append_or_stage_flat_history_records(
        &self,
        records: Vec<neo_storage::persistence::providers::static_file::FlatHistoryRecord>,
        durable: bool,
    ) {
        if records.is_empty() {
            return;
        }
        {
            let mut pending = self.pending_batch_flat_history.lock();
            if self.flat_history_batch_depth.load(Ordering::Acquire) > 0 {
                pending.extend(records);
                return;
            }
        }
        if let Some(history) = self.flat_history()
            && let Err(err) = history.append_blocks_batch(&records, durable)
        {
            if err.to_string().contains("not contiguous") {
                debug!(
                    target: "neo::state_service",
                    count = records.len(),
                    error = %err,
                    "detaching flat history store after non-contiguous height jump"
                );
                self.detach_flat_history();
            } else {
                warn!(
                    target: "neo::state_service",
                    count = records.len(),
                    error = %err,
                    "failed to append flat history reverse changesets"
                );
            }
        }
    }

    /// Rebuilds the pruned `PathTrie` bottom-up from live plain state at `tip_height`,
    /// refreshes this handler's in-memory root baseline, advances `state_store`'s
    /// local cursor when attached, and exits deferred catch-up mode.
    pub fn rebuild_deferred_mpt_at_tip(
        &self,
        store: &Arc<dyn neo_storage::persistence::Store>,
        state_store: Option<&Arc<dyn crate::state_service::StateStoreService>>,
        tip_height: u32,
    ) -> Result<Option<StateRoot>, StateServiceError> {
        if !self.is_state_root_enabled() || self.full_state {
            return Ok(None);
        }
        let (rebuilt_root, stats) = crate::state_service::snap_sync::rebuild_mpt_from_plain_state(
            store, tip_height, false,
        )?;
        {
            let mut trie_state = self.trie_state.lock();
            trie_state.current_root = Some(rebuilt_root.root_hash);
            trie_state.current_root_index = Some(tip_height);
            trie_state.current_root_node = None;
            trie_state.pending_state_root = None;
            trie_state.pending_root_node = None;
            trie_state.highest_persisted_root_index = Some(
                trie_state
                    .highest_persisted_root_index
                    .map_or(tip_height, |cur| cur.max(tip_height)),
            );
            trie_state.root_horizon_initialized = true;
        }
        self.undo_ring.clear();
        self.detach_flat_history();
        if let Some(ss) = state_store {
            let _ = ss.on_local_root_committed(&rebuilt_root);
        }
        self.catchup_deferred_dirty.store(false, Ordering::Release);
        self.catchup_defer_mpt.store(false, Ordering::Release);
        info!(
            target: "neo::state_service",
            tip_height,
            root = %rebuilt_root.root_hash,
            entries = stats.leaf_count,
            nodes = stats.nodes_written,
            "rebuilt deferred pruned PathTrie bottom-up near chain tip"
        );
        Ok(Some(rebuilt_root))
    }

    /// Attaches or clears a durable [`FlatHistoryStore`](neo_storage::persistence::providers::static_file::FlatHistoryStore)
    /// for recording per-block reverse deltas in pruned `PathTrie` mode.
    pub fn set_flat_history(
        &self,
        store: Option<Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>>,
    ) {
        let enabled = store.is_some();
        *self.flat_history.lock() = store;
        self.has_flat_history.store(enabled, Ordering::Release);
    }

    /// Returns the attached durable flat history store, if any.
    #[must_use]
    pub fn flat_history(
        &self,
    ) -> Option<Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>> {
        if !self.has_flat_history.load(Ordering::Acquire) {
            return None;
        }
        self.flat_history.lock().clone()
    }

    /// Enables the opt-in non-blocking Stage-B MPT worker pipeline on this handler.
    ///
    /// Forces `config.full_state = self.full_state` so the worker matches this
    /// handler's trie storage format (`0xf0` archive vs `0xf1` pruned).
    /// Leaving this disabled keeps the default synchronous commit path active
    /// (`--state-root-sync` Kill-Switch).
    pub fn enable_async_pipeline(
        &self,
        store: Arc<dyn neo_storage::persistence::Store>,
        state_store: Option<Arc<dyn crate::state_service::services::StateStoreService>>,
        mut config: crate::state_service::async_pipeline::AsyncStateRootConfig,
    ) -> Result<(), StateServiceError> {
        if !self.is_state_root_enabled() {
            return Err(StateServiceError::new(
                "cannot enable async MPT pipeline when state root tracking is disabled",
            ));
        }
        config.full_state = self.full_state;
        let fold_batch_roots = config.fold_batch_roots;
        let journal_changesets = config.journal_changesets;
        let shared_node_cache = self.trie_state.lock().node_cache.clone();
        let fh = Arc::clone(&self.flat_history);
        let has_fh = Arc::clone(&self.has_flat_history);
        let pending_fh = Arc::clone(&self.pending_batch_flat_history);
        let detach_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            *fh.lock() = None;
            has_fh.store(false, Ordering::Release);
            pending_fh.lock().clear();
        });
        let pipeline = Arc::new(
            crate::state_service::async_pipeline::AsyncStateRootPipeline::start_with_history_cache_and_detach(
                store,
                state_store,
                config,
                (!self.full_state).then(|| Arc::clone(&self.undo_ring)),
                (!self.full_state).then(|| self.flat_history()).flatten(),
                shared_node_cache,
                Some(detach_cb),
            )?,
        );
        self.async_folds_batch_roots
            .store(fold_batch_roots, Ordering::Release);
        self.async_journals_changesets
            .store(journal_changesets, Ordering::Release);
        *self.async_pipeline.lock() = Some(pipeline);
        self.has_async_pipeline.store(true, Ordering::Release);
        Ok(())
    }

    /// Begins a physical write-back batch scope that defers Stage-B async MPT
    /// submissions until the outermost Stage-A store transaction commits.
    pub fn begin_async_batch(&self) {
        let _guard = self.pending_batch_async_work.lock();
        self.async_batch_depth.fetch_add(1, Ordering::AcqRel);
    }

    /// Ends a physical write-back batch scope. On `committed == true` at depth 0,
    /// submits all buffered `AsyncBlockWork` entries in strict height order via
    /// [`AsyncStateRootPipeline::submit_batch`](crate::state_service::async_pipeline::AsyncStateRootPipeline::submit_batch).
    pub fn finish_async_batch(&self, committed: bool) -> Result<(), StateServiceError> {
        let works = {
            let mut pending = self.pending_batch_async_work.lock();
            let depth = self.async_batch_depth.load(Ordering::Acquire);
            if depth == 0 {
                return Ok(());
            }
            let next = depth - 1;
            self.async_batch_depth.store(next, Ordering::Release);
            if next > 0 {
                return Ok(());
            }
            if !committed {
                pending.clear();
                return Ok(());
            }
            std::mem::take(&mut *pending)
        };
        if works.is_empty() {
            return Ok(());
        }
        let pipeline = self.async_pipeline.lock().clone();
        if let Some(pipeline) = pipeline {
            pipeline.submit_batch(works)?;
        }
        Ok(())
    }

    /// Returns `true` when the async MPT pipeline is enabled and synchronous
    /// per-block post-persist root callbacks (`event_sink` or `post_persist`
    /// subscribers) are attached, requiring single-block physical commits so
    /// Stage-B never commits ahead of an uncommitted Stage-A write-back batch.
    #[must_use]
    pub fn needs_sync_root_on_commit(&self, context: Option<&dyn StateCommitContext>) -> bool {
        self.has_async_pipeline.load(Ordering::Acquire)
            && (self.event_sink.is_some()
                || context.is_some_and(|c| {
                    c.has_post_persist_subscribers() || c.has_validated_root_persisted_subscribers()
                }))
    }

    pub(super) fn submit_or_stage_async_work(
        &self,
        work: crate::state_service::async_pipeline::AsyncBlockWork,
        _allow_defer: bool,
    ) -> Result<bool, StateServiceError> {
        // NEVER bypass an active Stage-A physical write-back batch (`async_batch_depth > 0`):
        // submitting to Stage-B before `store.finish_block_batch()` commits MPT/StateRoot
        // ahead of uncommitted plain ledger state, corrupting MDBX if the batch rolls back.
        {
            let mut pending = self.pending_batch_async_work.lock();
            if self.async_batch_depth.load(Ordering::Acquire) > 0 {
                pending.push(work);
                return Ok(true);
            }
        }
        let pipeline = self.async_pipeline.lock().clone();
        if let Some(pipeline) = pipeline {
            pipeline.submit(work)?;
        }
        Ok(false)
    }

    /// Gracefully drains and stops the Stage-B async MPT worker pipeline if
    /// one is running.
    pub fn shutdown_async_pipeline(
        &self,
        timeout: std::time::Duration,
    ) -> Result<(), StateServiceError> {
        let pipeline = {
            let mut guard = self.async_pipeline.lock();
            self.has_async_pipeline.store(false, Ordering::Release);
            guard.take()
        };
        if let Some(pipeline) = pipeline {
            match Arc::try_unwrap(pipeline) {
                Ok(p) => p.shutdown(timeout)?,
                Err(p) => {
                    p.flush(timeout)?;
                }
            }
        }
        Ok(())
    }

    /// Stages a pre-extracted folded-span changeset directly for the Stage-B async
    /// MPT worker without re-scanning the cumulative snapshot or capturing undo deltas.
    pub(crate) fn stage_folded_span_changes(
        &self,
        start_height: u32,
        end_height: u32,
        end_block_hash: UInt256,
        cumulative_for_reverse: &PersistenceDataCache,
        mut changes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) -> Result<(), StateServiceError> {
        if start_height > end_height {
            return Err(StateServiceError::new(format!(
                "invalid folded span {start_height}..={end_height}"
            )));
        }
        if !self.is_state_root_enabled() || !self.has_async_pipeline.load(Ordering::Acquire) {
            return Ok(());
        }
        if changes.len() > 1 {
            changes.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        }
        let reverse_changes = (start_height == end_height && self.async_needs_reverse_changes())
            .then(|| capture_reverse_changes_from_current(cumulative_for_reverse, &changes));
        let write_journal = self.async_journals_changesets.load(Ordering::Acquire)
            && !self.async_fast_sync_skip_journal.load(Ordering::Acquire);
        if write_journal {
            let payload = crate::state_service::async_pipeline::encode_changeset_journal(&changes)?;
            let raw_key = crate::state_service::async_pipeline::pending_changeset_span_raw_key(
                start_height,
                end_height,
            );
            cumulative_for_reverse
                .stage_bulk_raw_slice(&raw_key, &payload)
                .map_err(|e| {
                    StateServiceError::new(format!(
                        "failed to stage async folded span journal {start_height}..={end_height}: {e}"
                    ))
                })?;
        }
        self.submit_or_stage_async_work(
            crate::state_service::async_pipeline::AsyncBlockWork {
                span_start_height: start_height,
                height: end_height,
                block_hash: end_block_hash,
                changeset: changes,
                reverse_changes,
                journaled: write_journal,
            },
            true,
        )
        .map(|_| ())
    }

    /// Commits (or stages for Stage-B async MPT) a folded empty-block span
    /// `[start_height, end_height]` whose net contract storage deltas are already
    /// staged inside `snapshot`.
    ///
    /// Because Neo's MPT excludes `LedgerContract (-4)` and `STATE_ROOT_STORAGE_ID`,
    /// applying the folded net contract writes once at `end_height` produces the
    /// exact bit-for-bit identical `StateRoot(end_height)` as stepping through
    /// every empty block individually.
    pub(crate) fn stage_folded_span(
        &self,
        start_height: u32,
        end_height: u32,
        end_block_hash: UInt256,
        snapshot: &PersistenceDataCache,
        state_store: Option<&dyn crate::state_service::StateStoreService>,
    ) -> Result<Option<StateRoot>, StateServiceError> {
        if start_height > end_height {
            return Err(StateServiceError::new(format!(
                "invalid folded span {start_height}..={end_height}"
            )));
        }
        if !self.is_state_root_enabled() {
            return Ok(None);
        }
        let mut changes =
            snapshot.extract_raw_changes_excluding_contracts(&[-4, STATE_ROOT_STORAGE_ID]);
        if changes.len() > 1 {
            changes.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        }
        if self.has_async_pipeline.load(Ordering::Acquire) {
            let need_reverse = start_height == end_height && self.async_needs_reverse_changes();
            let reverse_changes = need_reverse.then(|| capture_reverse_changes(snapshot, &changes));
            let write_journal = self.async_journals_changesets.load(Ordering::Acquire)
                && !self.async_fast_sync_skip_journal.load(Ordering::Acquire);
            if write_journal {
                let payload =
                    crate::state_service::async_pipeline::encode_changeset_journal(&changes)?;
                let raw_key = crate::state_service::async_pipeline::pending_changeset_span_raw_key(
                    start_height,
                    end_height,
                );
                snapshot
                    .stage_bulk_raw_slice(&raw_key, &payload)
                    .map_err(|e| {
                        StateServiceError::new(format!(
                            "failed to stage async folded span journal {start_height}..={end_height}: {e}"
                        ))
                    })?;
            }
            self.submit_or_stage_async_work(
                crate::state_service::async_pipeline::AsyncBlockWork {
                    span_start_height: start_height,
                    height: end_height,
                    block_hash: end_block_hash,
                    changeset: changes,
                    reverse_changes,
                    journaled: write_journal,
                },
                true,
            )?;
            return Ok(None);
        }
        let cache_enabled = self.node_cache_enabled.load(Ordering::Relaxed);
        let (previous_root, root_node, node_cache, mut scratch, committed_index) = {
            let mut trie_state = self.trie_state.lock();
            if trie_state.pending_state_root.is_some() {
                return Err(StateServiceError::new(
                    "cannot apply folded span while another state root is pending",
                ));
            }
            let node_cache = cache_enabled
                .then(|| trie_state.node_cache.as_ref().map(Arc::clone))
                .flatten();
            (
                trie_state.current_root,
                trie_state.current_root_node.take(),
                node_cache,
                std::mem::take(&mut trie_state.scratch),
                trie_state.current_root_index,
            )
        };
        let effective_committed_index = if !self.full_state && committed_index.is_none() {
            self.recoverable_local_root_index().ok().flatten()
        } else {
            committed_index
        };
        let expected_prev = start_height.checked_sub(1);
        if !self.full_state && start_height > 0 && effective_committed_index != expected_prev {
            self.trie_state.lock().scratch = scratch;
            return Err(StateServiceError::new(format!(
                "folded span {start_height}..={end_height} is not contiguous with committed state root {effective_committed_index:?}"
            )));
        }
        let folded_span = start_height != end_height;
        let pending_undo =
            (!self.full_state && !folded_span).then(|| capture_reverse_changes(snapshot, &changes));
        let (root_hash, next_node) = match self.compute_state_root_from_state(
            snapshot,
            previous_root,
            root_node,
            node_cache,
            &mut scratch,
            StateRootBatch::OwnedMut(&mut changes),
            None,
            false,
        ) {
            Ok(ok) => ok,
            Err(err) => {
                self.trie_state.lock().scratch = scratch;
                return Err(err);
            }
        };
        let state_root = StateRoot::new_current(end_height, root_hash);
        let root_key = state_root_record_key(end_height);
        let encoded_root = StorageItem::from_bytes(serialize_state_root_record(&state_root));
        if let Some(existing) = snapshot.try_get_uncached(&root_key) {
            let decoded =
                deserialize_state_root_record(end_height, existing.value()).ok_or_else(|| {
                    StateServiceError::new(format!(
                        "corrupt existing state root at height {end_height}"
                    ))
                })?;
            if decoded.version != state_root.version || decoded.root_hash != root_hash {
                self.trie_state.lock().scratch = scratch;
                return Err(StateServiceError::new(format!(
                    "state root conflict at folded span tip {end_height}: existing {} != computed {root_hash}",
                    decoded.root_hash
                )));
            }
        } else {
            snapshot
                .try_add(root_key, encoded_root)
                .map_err(|e| StateServiceError::new(format!("stage folded state root: {e}")))?;
        }
        let mut cursor_raw_key = [0u8; 5];
        cursor_raw_key[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
        cursor_raw_key[4] = PREFIX_LOCAL_ROOT_INDEX;
        snapshot
            .stage_bulk_raw_slice(&cursor_raw_key, &u64::from(end_height).to_be_bytes())
            .map_err(|e| StateServiceError::new(format!("stage folded local root cursor: {e}")))?;
        if !self.full_state && !folded_span && self.has_flat_history.load(Ordering::Acquire) {
            stage_root_height_raw_in_snapshot(snapshot, &root_hash, end_height)?;
        }
        *self.pending_undo.lock() = pending_undo.map(|reverse_changes| {
            (
                end_height,
                previous_root.unwrap_or_else(UInt256::zero),
                root_hash,
                reverse_changes,
            )
        });
        {
            let mut trie_state = self.trie_state.lock();
            trie_state.scratch = scratch;
            trie_state.pending_state_root = Some(state_root.clone());
            trie_state.pending_root_node = Some(next_node);
            trie_state.pending_folded_span_detached = folded_span;
        }
        if let Some(ss) = state_store {
            // Notify caller to commit after physical store commit via `finish_folded_span`.
            let _ = ss;
        }
        Ok(Some(state_root))
    }

    /// Commits (when `committed == true`) or rolls back the baseline staged by
    /// [`Self::stage_folded_span`] after the physical MDBX batch transaction finishes.
    pub(crate) fn finish_folded_span(
        &self,
        committed: bool,
        state_store: Option<&dyn crate::state_service::StateStoreService>,
    ) {
        let pending_undo = self.pending_undo.lock().take();
        let (pending_root, detach_history) = {
            let mut trie_state = self.trie_state.lock();
            let pending = trie_state.pending_state_root.take();
            let node = trie_state.pending_root_node.take();
            let detach = trie_state.pending_folded_span_detached;
            trie_state.pending_folded_span_detached = false;
            if committed && let Some(ref root) = pending {
                trie_state.current_root = Some(root.root_hash);
                trie_state.current_root_index = Some(root.index);
                trie_state.current_root_node = node;
                trie_state.highest_persisted_root_index = Some(
                    trie_state
                        .highest_persisted_root_index
                        .map_or(root.index, |cur| cur.max(root.index)),
                );
                trie_state.root_horizon_initialized = true;
            }
            (pending, detach)
        };
        if committed && detach_history {
            self.detach_flat_history();
            self.undo_ring.clear();
        } else if committed
            && let Some((undo_height, prev_root, new_root, reverse_changes)) = pending_undo
        {
            if self.has_flat_history.load(Ordering::Acquire) {
                let record = neo_storage::persistence::providers::static_file::FlatHistoryRecord {
                    height: undo_height,
                    prev_root: prev_root.to_array(),
                    new_root: new_root.to_array(),
                    reverse_changes: reverse_changes.clone(),
                };
                self.append_or_stage_flat_history_records(vec![record], true);
            }
            self.undo_ring
                .record_block(undo_height, prev_root, new_root, reverse_changes);
        }
        if committed && let (Some(root), Some(ss)) = (pending_root, state_store) {
            let _ = ss.on_local_root_committed(&root);
        }
    }

    /// Returns whether the non-blocking Stage-B MPT worker pipeline is enabled.
    #[inline]
    #[must_use]
    pub fn is_async_pipeline_enabled(&self) -> bool {
        self.has_async_pipeline.load(Ordering::Acquire)
    }

    /// Returns whether Stage-B async work requires per-block `reverse_changes`.
    #[inline]
    #[must_use]
    pub(crate) fn async_needs_reverse_changes(&self) -> bool {
        !self.full_state
            && (self.has_flat_history.load(Ordering::Acquire)
                || !self.async_folds_batch_roots.load(Ordering::Acquire))
    }

    /// Toggles skipping per-block `0xf5` crash-recovery journal rows during
    /// checkpoint-gated offline fast-sync imports.
    pub fn set_async_fast_sync_skip_journal(&self, skip: bool) {
        self.async_fast_sync_skip_journal
            .store(skip, Ordering::Release);
    }

    /// Stages a direct zero-overlay block changeset (and optional `0xf5` recovery
    /// journal written via commit-only raw staging) for the Stage-B async pipeline.
    pub(crate) fn stage_direct_async_block(
        &self,
        height: u32,
        block_hash: UInt256,
        cumulative_snapshot: &PersistenceDataCache,
        changes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        reverse_changes: Option<Vec<(Vec<u8>, Option<Vec<u8>>)>>,
    ) -> Result<(), StateServiceError> {
        let write_journal = self.async_journals_changesets.load(Ordering::Acquire)
            && !self.async_fast_sync_skip_journal.load(Ordering::Acquire);
        if write_journal {
            let payload = crate::state_service::async_pipeline::encode_changeset_journal(&changes)?;
            let raw_key = crate::state_service::async_pipeline::pending_changeset_raw_key(height);
            cumulative_snapshot
                .stage_bulk_raw_slice(&raw_key, &payload)
                .map_err(|e| {
                    StateServiceError::new(format!(
                        "failed to stage async changeset journal at height {height}: {e}"
                    ))
                })?;
        }
        self.submit_or_stage_async_work(
            crate::state_service::async_pipeline::AsyncBlockWork {
                span_start_height: height,
                height,
                block_hash,
                changeset: changes,
                reverse_changes,
                journaled: write_journal,
            },
            true,
        )
        .map(|_| ())
    }

    /// Blocks until the Stage-B MPT worker has committed at least `target_height`.
    ///
    /// Returns `Ok(None)` when running in synchronous commit mode.
    pub fn wait_until_height(
        &self,
        target_height: u32,
        timeout: std::time::Duration,
    ) -> Result<Option<UInt256>, StateServiceError> {
        if !self.has_async_pipeline.load(Ordering::Acquire) {
            return Ok(None);
        }
        let pipeline = self.async_pipeline.lock().clone();
        match pipeline {
            Some(p) => p.wait_until_height(target_height, timeout).map(Some),
            None => Ok(None),
        }
    }

    /// Returns Stage-B pipeline telemetry when async mode is enabled.
    #[must_use]
    pub fn async_pipeline_stats(
        &self,
    ) -> Option<crate::state_service::async_pipeline::AsyncStateRootStats> {
        if !self.has_async_pipeline.load(Ordering::Acquire) {
            return None;
        }
        self.async_pipeline.lock().as_ref().map(|p| p.stats())
    }

    /// Stage-A committing path used when [`Self::enable_async_pipeline`] is active:
    /// extracts sorted contract changes, writes the crash-recovery `0xf5` journal
    /// record inside the block snapshot, and queues the work for submission after
    /// Stage A durably commits.
    pub(super) fn stage_async_committing_block(
        &self,
        height: u32,
        block_hash: UInt256,
        snapshot: &PersistenceDataCache,
        retain_pending_changes: bool,
    ) -> Result<(), StateServiceError> {
        let mut changes =
            snapshot.extract_raw_changes_excluding_contracts(&[-4, STATE_ROOT_STORAGE_ID]);
        if changes.len() > 1 {
            changes.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        }
        let write_journal = self.async_journals_changesets.load(Ordering::Acquire)
            && !self.async_fast_sync_skip_journal.load(Ordering::Acquire);
        if write_journal {
            crate::state_service::async_pipeline::AsyncStateRootPipeline::stage_journal_in_snapshot(
                snapshot, height, &changes,
            )?;
        }
        if retain_pending_changes {
            *self.pending_changes.lock() = Some(Arc::new(changes.clone()));
            self.has_pending_changes.store(true, Ordering::Release);
        }
        let need_reverse = self.async_needs_reverse_changes();
        let reverse_changes = need_reverse.then(|| capture_reverse_changes(snapshot, &changes));
        *self.pending_async_work.lock() =
            Some(crate::state_service::async_pipeline::AsyncBlockWork {
                span_start_height: height,
                height,
                block_hash,
                changeset: changes,
                reverse_changes,
                journaled: write_journal,
            });
        Ok(())
    }

    /// Returns the bounded in-memory undo ring retaining recent reverse deltas
    /// in pruned path-addressed mode (`full_state = false`).
    #[must_use]
    pub fn undo_ring(&self) -> &Arc<crate::state_service::undo_ring::StateUndoRing> {
        &self.undo_ring
    }

    /// Returns whether this handler persists full archive hash-addressed MPT
    /// history (`true`) or pruned path-addressed MPT state (`false`).
    #[inline]
    #[must_use]
    pub const fn is_full_state(&self) -> bool {
        self.full_state
    }

    /// Enables or bypasses compact-node caching for subsequent trie operations.
    /// Disabling does not clear existing entries or reset statistics.
    pub fn set_node_cache_enabled(&self, enabled: bool) {
        self.node_cache_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Replaces the cache with an empty bounded cache for an explicit cold A/B run.
    /// Content-addressed persistent nodes and the committed root are unaffected.
    pub fn reset_node_cache_capacity(&self, capacity: NonZeroUsize) {
        let mut trie_state = self.trie_state.lock();
        if trie_state.node_cache.is_some() {
            trie_state.node_cache = Some(Arc::new(GlobalNodeCache::with_capacity(capacity)));
        }
    }

    /// Returns cache activity without changing execution or eviction state.
    #[must_use]
    pub fn node_cache_stats(&self) -> StateRootNodeCacheStats {
        let (cache, (mut warm_root_nodes, mut warm_root_estimated_bytes)) = {
            let trie_state = self.trie_state.lock();
            (
                trie_state.node_cache.clone(),
                trie_state
                    .current_root_node
                    .as_ref()
                    .map_or((0, 0), neo_mpt::Node::resolved_retention_stats),
            )
        };
        if warm_root_nodes == 0
            && self.has_async_pipeline.load(Ordering::Acquire)
            && let Some(ref pipeline) = *self.async_pipeline.lock()
        {
            (warm_root_nodes, warm_root_estimated_bytes) = pipeline.warm_root_retention_stats();
        }
        let (hits, misses, hit_rate_percent) =
            cache.as_ref().map_or((0, 0, 0.0), |cache| cache.stats());
        StateRootNodeCacheStats {
            enabled: cache.is_some() && self.node_cache_enabled.load(Ordering::Relaxed),
            capacity: cache.as_ref().map_or(0, |cache| cache.capacity()),
            entries: cache.as_ref().map_or(0, |cache| cache.len()),
            hits,
            misses,
            hit_rate_percent,
            warm_root_nodes,
            warm_root_estimated_bytes,
        }
    }

    /// Attaches or removes the observation-only state-root timing sink.
    pub fn set_profile_sink(&self, sink: Option<StateRootProfileSink>) {
        let registered = sink.is_some();
        *self.profile_sink.lock() = sink;
        self.has_profile_sink.store(registered, Ordering::Release);
    }

    /// Returns whether a state-root timing sink is currently attached.
    ///
    /// This is observation-only introspection used to prove the embedding
    /// wired profiling; it never enables profiling by itself.
    #[must_use]
    pub fn profile_sink_registered(&self) -> bool {
        self.has_profile_sink.load(Ordering::Acquire)
    }

    /// Attaches an observer invoked whenever a validated state root is
    /// persisted and announced.
    ///
    /// This is the embedding seam for consumers that cannot be reached through
    /// the `NeoSystemContext` event stream (e.g. tests and embedders).
    #[must_use]
    pub fn with_event_sink(
        mut self,
        sink: Arc<dyn Fn(ValidatedRootPersisted) + Send + Sync>,
    ) -> Self {
        self.event_sink = Some(sink);
        self
    }

    /// Commits state changes for a block by computing its state root.
    ///
    /// This method:
    /// 1. Extracts the block's storage changes from the snapshot
    /// 2. Applies them to the incremental MPT trie extending the previously
    ///    persisted root
    /// 3. Stages the resulting trie nodes and root record in this block's snapshot
    /// 4. Stores the root as pending, awaiting the committed handler
    ///
    /// A block with no storage changes keeps the previous root unchanged. A
    /// block with no changes and no previous root is rejected: an empty state
    /// trie has no representable root in this MPT port.
    ///
    /// # Arguments
    /// * `height` - Block height to compute state root for
    /// * `snapshot` - Data cache carrying the block's storage changes
    ///
    /// # Reference
    /// C# Neo StateService: StatePlugin.OnCommitting computes state root from snapshot
    pub fn commit_block(
        &self,
        height: u32,
        snapshot: &PersistenceDataCache,
    ) -> Result<(), StateServiceError> {
        self.commit_block_with_options(height, snapshot, true, true)
    }

    pub(super) fn commit_block_with_options(
        &self,
        height: u32,
        snapshot: &PersistenceDataCache,
        parallel_hash: bool,
        retain_pending_changes: bool,
    ) -> Result<(), StateServiceError> {
        self.commit_block_with_options_and_horizon(
            height,
            snapshot,
            parallel_hash,
            retain_pending_changes,
            None,
        )
    }

    pub(super) fn commit_block_with_options_and_horizon(
        &self,
        height: u32,
        snapshot: &PersistenceDataCache,
        parallel_hash: bool,
        retain_pending_changes: bool,
        validated_horizon: Option<Option<u32>>,
    ) -> Result<(), StateServiceError> {
        self.commit_block_with_options_and_horizon_root(
            height,
            snapshot,
            parallel_hash,
            retain_pending_changes,
            validated_horizon,
            None,
        )
        .map(|_| ())
    }

    /// Same as [`Self::commit_block_with_options_and_horizon`] while returning the
    /// computed `(height, root_hash)` so callers can stage the local-root cursor
    /// without re-locking the trie state to read the pending root back.
    pub(super) fn commit_block_with_options_and_horizon_root(
        &self,
        height: u32,
        snapshot: &PersistenceDataCache,
        parallel_hash: bool,
        retain_pending_changes: bool,
        validated_horizon: Option<Option<u32>>,
        validated_store: Option<&dyn crate::state_service::StateStoreService>,
    ) -> Result<Option<(u32, UInt256)>, StateServiceError> {
        if !self.is_state_root_enabled() {
            return Ok(None);
        }
        debug!(
            target: "neo::state_service",
            height,
            "computing state root for block"
        );

        let profile_sink = if self.has_profile_sink.load(Ordering::Acquire) {
            self.profile_sink.lock().clone()
        } else {
            None
        };
        let extraction_started = profile_sink.as_ref().map(|_| Instant::now());
        let mpt_profile = if profile_sink.is_some() {
            Some(Arc::new(MptProfile::default()))
        } else {
            None
        };

        // Take reusable trie/change buffers under a single lock acquisition before
        // extracting snapshot changes so buffer capacities are preserved across blocks.
        let need_horizon = validated_store.is_some() || validated_horizon.is_some();
        let cache_enabled = self.node_cache_enabled.load(Ordering::Relaxed);
        let (
            previous_root,
            root_node,
            node_cache,
            mut scratch,
            reusable_changes,
            (horizon_initialized, highest_persisted),
            committed_index,
        ) = {
            let mut trie_state = self.trie_state.lock();
            let horizon = if need_horizon {
                if !trie_state.root_horizon_initialized {
                    let scanned = Self::scan_highest_persisted_root_index(&self.store_cache);
                    trie_state.highest_persisted_root_index = scanned;
                    trie_state.root_horizon_initialized = true;
                }
                (
                    trie_state.root_horizon_initialized,
                    trie_state.highest_persisted_root_index,
                )
            } else {
                (false, None)
            };
            let committed_index = trie_state.current_root_index;
            let node_cache = cache_enabled
                .then(|| trie_state.node_cache.as_ref().map(Arc::clone))
                .flatten();
            (
                trie_state.current_root,
                trie_state.current_root_node.take(),
                node_cache,
                std::mem::take(&mut trie_state.scratch),
                if retain_pending_changes {
                    Vec::new()
                } else {
                    std::mem::take(&mut trie_state.changes_scratch)
                },
                horizon,
                committed_index,
            )
        };
        let effective_committed_index = if !self.full_state && committed_index.is_none() {
            self.recoverable_local_root_index().ok().flatten()
        } else {
            committed_index
        };
        let pruned_height_gap = !self.full_state
            && (self.catchup_deferred_dirty.load(Ordering::Acquire)
                || (height > 0 && effective_committed_index != Some(height - 1)));

        // Capture contract changes before adding state-service entries to the snapshot.
        // Neo's MPT commits contract storage only. LedgerContract indexes (-4)
        // and StateService bookkeeping (STATE_ROOT_STORAGE_ID) are excluded.
        let mut changes = if retain_pending_changes {
            snapshot.extract_raw_changes_excluding_contracts(&[-4, STATE_ROOT_STORAGE_ID])
        } else {
            let mut buf = reusable_changes;
            snapshot.extract_raw_changes_excluding_contracts_into(
                &[-4, STATE_ROOT_STORAGE_ID],
                &mut buf,
            );
            buf
        };
        // PersistenceDataCache uses a HashMap, so its iteration order randomly jumps around
        // the trie. Lexicographic storage-key order is also MPT nibble-path order:
        // adjacent updates can then reuse the path resolved by the previous put.
        // Keys are unique and MPT updates are order-independent for the final root.
        if changes.len() > 1 {
            changes.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        }
        let change_count = changes.len();
        let staged_undo = if !self.full_state && !pruned_height_gap {
            let prev_root = previous_root.unwrap_or_else(UInt256::zero);
            let reverse_changes = capture_reverse_changes(snapshot, &changes);
            Some((height, prev_root, reverse_changes))
        } else {
            None
        };
        let change_extraction = extraction_started.map(|started| started.elapsed());
        let mpt_started = profile_sink.as_ref().map(|_| Instant::now());
        let (staged_changes_for_commit, root_hash, root_node, returned_changes) =
            if pruned_height_gap {
                warn!(
                    target: "neo::state_service",
                    height,
                    committed_index = ?effective_committed_index,
                    dirty = self.catchup_deferred_dirty.load(Ordering::Acquire),
                    "pruned PathTrie height gap detected; rebuilding exact state root atomically from snapshot"
                );
                let rebuilt_hash =
                    match crate::state_service::snap_sync::rebuild_pruned_path_trie_in_snapshot(
                        snapshot,
                    ) {
                        Ok(h) => h,
                        Err(err) => {
                            let mut trie_state = self.trie_state.lock();
                            trie_state.scratch = scratch;
                            if !retain_pending_changes {
                                changes.clear();
                                trie_state.changes_scratch = changes;
                            }
                            return Err(err);
                        }
                    };
                let staged = retain_pending_changes.then(|| Arc::new(changes));
                let empty_hash = Trie::<BlockTrieNodeStore<'_>>::empty_root_hash();
                let rebuilt_node = if rebuilt_hash.is_zero() || rebuilt_hash == empty_hash {
                    neo_mpt::Node::new()
                } else {
                    neo_mpt::Node::new_hash(rebuilt_hash)
                };
                (staged, rebuilt_hash, rebuilt_node, None)
            } else if retain_pending_changes {
                let changes = Arc::new(changes);
                let res = self.compute_state_root_from_state(
                    snapshot,
                    previous_root,
                    root_node,
                    node_cache,
                    &mut scratch,
                    StateRootBatch::Borrowed(&changes),
                    mpt_profile.clone(),
                    parallel_hash,
                );
                let (root_hash, root_node) = match res {
                    Ok(ok) => ok,
                    Err(err) => {
                        self.trie_state.lock().scratch = scratch;
                        return Err(err);
                    }
                };
                (Some(changes), root_hash, root_node, None)
            } else {
                let res = self.compute_state_root_from_state(
                    snapshot,
                    previous_root,
                    root_node,
                    node_cache,
                    &mut scratch,
                    StateRootBatch::OwnedMut(&mut changes),
                    mpt_profile.clone(),
                    parallel_hash,
                );
                let (root_hash, root_node) = match res {
                    Ok(ok) => ok,
                    Err(err) => {
                        changes.clear();
                        let mut trie_state = self.trie_state.lock();
                        trie_state.scratch = scratch;
                        trie_state.changes_scratch = changes;
                        return Err(err);
                    }
                };
                (None, root_hash, root_node, Some(changes))
            };
        let mpt = mpt_started.map(|started| started.elapsed());
        let state_root = StateRoot::new_current(height, root_hash);
        let raw_root_key = state_root_record_raw_key(height);
        let current_validated_horizon = validated_store
            .map(crate::state_service::StateStoreService::validated_root_index_opt)
            .or(validated_horizon);
        let skip_existing_probe = if let Some(validated_max) = current_validated_horizon {
            horizon_initialized
                && highest_persisted.is_none_or(|max| height > max)
                && validated_max.is_none_or(|max| height > max)
                && !snapshot.contains_state_root_key_cached(PREFIX_STATE_ROOT, &raw_root_key)
        } else {
            false
        };
        let stage_result = if skip_existing_probe {
            // Unsigned StateRoot record is always 34 bytes: `[root_hash(32), version(1), 0u8(1)]`.
            let mut root_val = [0u8; 34];
            root_val[..32].copy_from_slice(state_root.root_hash.as_ref());
            root_val[32] = state_root.version;
            root_val[33] = 0;
            snapshot
                .stage_bulk_raw_slice(&raw_root_key, &root_val)
                .map_err(|error| {
                    StateServiceError::new(format!(
                        "failed to stage state root at index {height}: {error}"
                    ))
                })
        } else {
            let root_key = state_root_record_key(height);
            let encoded_root = StorageItem::from_bytes(serialize_state_root_record(&state_root));
            (|| -> Result<(), StateServiceError> {
                if let Some(existing_item) = snapshot.try_get_uncached(&root_key) {
                    let existing = deserialize_state_root_record(height, existing_item.value())
                        .ok_or_else(|| {
                            StateServiceError::new(format!(
                                "corrupt existing state root record at index {height}"
                            ))
                        })?;
                    if existing.version != state_root.version || existing.root_hash != root_hash {
                        return Err(StateServiceError::new(format!(
                            "state root conflict at index {height}: existing {} != computed {root_hash}",
                            existing.root_hash
                        )));
                    }
                    if existing.witness.is_none() {
                        snapshot
                            .try_update(root_key, encoded_root)
                            .map_err(|error| {
                                StateServiceError::new(format!(
                                    "failed to update state root at index {height}: {error}"
                                ))
                            })?;
                    }
                } else {
                    snapshot.try_add(root_key, encoded_root).map_err(|error| {
                        StateServiceError::new(format!(
                            "failed to stage state root at index {height}: {error}"
                        ))
                    })?;
                }
                Ok(())
            })()
        };
        if let Err(err) = stage_result {
            let mut trie_state = self.trie_state.lock();
            trie_state.scratch = scratch;
            if let Some(mut buf) = returned_changes {
                buf.clear();
                trie_state.changes_scratch = buf;
            }
            return Err(err);
        }
        if !self.full_state && !pruned_height_gap && self.has_flat_history.load(Ordering::Acquire) {
            stage_root_height_raw_in_snapshot(snapshot, &root_hash, height)?;
        }
        if let Some(changes) = staged_changes_for_commit {
            *self.pending_changes.lock() = Some(changes);
            self.has_pending_changes.store(true, Ordering::Release);
        }
        if let Some((undo_height, prev_root, reverse_changes)) = staged_undo {
            *self.pending_undo.lock() = Some((undo_height, prev_root, root_hash, reverse_changes));
        }
        {
            let mut trie_state = self.trie_state.lock();
            trie_state.scratch = scratch;
            if let Some(mut buf) = returned_changes {
                buf.clear();
                trie_state.changes_scratch = buf;
            }
            trie_state.pending_state_root = Some(state_root);
            trie_state.pending_root_node = Some(root_node);
            trie_state.pending_folded_span_detached = pruned_height_gap;
        }
        if let (Some(sink), Some(change_extraction), Some(mpt)) =
            (profile_sink, change_extraction, mpt)
        {
            sink(StateRootCommitProfile {
                change_extraction,
                mpt,
                mpt_detail: mpt_profile.as_deref().map_or_default(MptProfile::snapshot),
            });
        }

        debug!(
            target: "neo::state_service",
            height,
            %root_hash,
            changes = change_count,
            "state root computed and staged successfully"
        );

        Ok(Some((height, root_hash)))
    }

    /// Computes the state root hash by applying the given storage changes to
    /// the incremental MPT trie.
    ///
    /// The trie extends the previously persisted root, so historical roots
    /// remain provable (shared nodes are never removed: `full_state = true`).
    ///
    /// # Reference
    /// C# Neo StateService: GetLocalRootHash() - computes MPT root from snapshot
    #[allow(clippy::too_many_arguments)]
    fn compute_state_root_from_state(
        &self,
        snapshot: &PersistenceDataCache,
        previous_root: Option<UInt256>,
        root_node: Option<neo_mpt::Node>,
        node_cache: Option<Arc<GlobalNodeCache>>,
        scratch: &mut MptScratch,
        changes: StateRootBatch<'_>,
        profile: Option<Arc<MptProfile>>,
        parallel_hash: bool,
    ) -> Result<(UInt256, neo_mpt::Node), StateServiceError> {
        if changes.is_empty() {
            return match previous_root {
                Some(previous_root) => {
                    let root_node = root_node.unwrap_or_else(|| {
                        if previous_root.is_zero()
                            || previous_root == Trie::<BlockTrieNodeStore<'_>>::empty_root_hash()
                        {
                            neo_mpt::Node::new()
                        } else {
                            neo_mpt::Node::new_hash(previous_root)
                        }
                    });
                    Ok((previous_root, root_node))
                }
                None => Ok((
                    Trie::<BlockTrieNodeStore<'_>>::empty_root_hash(),
                    neo_mpt::Node::new(),
                )),
            };
        }

        let block_store = Arc::new(BlockTrieNodeStore {
            persisted: self.node_store.as_ref(),
            snapshot,
        });
        if !self.full_state {
            let empty_hash = Trie::<BlockTrieNodeStore<'_>>::empty_root_hash();
            let mut trie = match root_node {
                Some(node) => PathTrie::from_root_node_and_scratch(block_store, node, scratch),
                None => match previous_root {
                    None => PathTrie::from_root_node_and_scratch(
                        block_store,
                        neo_mpt::Node::new(),
                        scratch,
                    ),
                    Some(root) if root.is_zero() || root == empty_hash => {
                        PathTrie::from_root_node_and_scratch(
                            block_store,
                            neo_mpt::Node::new(),
                            scratch,
                        )
                    }
                    Some(root) => PathTrie::open_verified(block_store, root)
                        .map_err(|e| StateServiceError::new(format!("path MPT open failed: {e}")))?
                        .ok_or_else(|| {
                            StateServiceError::new(format!(
                                "path MPT baseline root {root} missing from storage"
                            ))
                        })?,
                },
            }
            .with_node_cache(node_cache);
            if let Some(profile) = profile {
                trie = trie.with_profile(profile);
            }
            let slice = match changes {
                StateRootBatch::OwnedMut(items) => items.as_slice(),
                StateRootBatch::Borrowed(items) => items,
            };
            trie.apply_batch(slice)
                .map_err(|e| StateServiceError::new(format!("path MPT batch failed: {e}")))?;
            trie.commit()
                .map_err(|e| StateServiceError::new(format!("path MPT commit failed: {e}")))?;
            let root_hash = trie.root_hash().unwrap_or(empty_hash);
            return Ok((root_hash, trie.into_root_and_scratch(scratch)));
        }

        // The baseline root node is moved out of the committed state and put back
        // only when this block commits. Trie updates detach shared Arc subtrees
        // copy-on-write, so historical roots stay immutable; on abort or rollback
        // the baseline is rebuilt lazily from the persisted previous root.
        let root_node = root_node.unwrap_or_else(|| match previous_root {
            None => neo_mpt::Node::new(),
            Some(root)
                if root.is_zero() || root == Trie::<BlockTrieNodeStore<'_>>::empty_root_hash() =>
            {
                neo_mpt::Node::new()
            }
            Some(root) => neo_mpt::Node::new_hash(root),
        });
        let mut trie = Trie::new_with_root_node_and_scratch(
            block_store,
            root_node,
            // Full-state mode retains nodes shared with older roots, which is
            // required for proof generation against historical roots.
            true,
            node_cache,
            scratch,
        );
        if let Some(profile) = profile {
            trie = trie.with_profile(profile);
        }

        let apply_result = match changes {
            StateRootBatch::OwnedMut(items) => {
                trie.apply_sorted_owned_batch_draining(items, parallel_hash)
            }
            StateRootBatch::Borrowed(items) => trie.apply_sorted_batch(items, parallel_hash),
        };
        if let Err(e) = apply_result {
            drop(trie);
            return Err(StateServiceError::new(format!(
                "MPT batch update failed: {e}"
            )));
        }

        // Flush the new/changed nodes into the shared node store so they commit
        // atomically with this block.
        if let Err(e) = trie.commit_with_parallelism(parallel_hash) {
            drop(trie);
            return Err(StateServiceError::new(format!("MPT commit failed: {e}")));
        }
        let root_hash = trie
            .root_hash()
            .unwrap_or_else(Trie::<BlockTrieNodeStore<'_>>::empty_root_hash);
        let next_root = trie.into_root_node_and_scratch(scratch);
        Ok((root_hash, next_root))
    }

    /// Direct zero-`StoreTransaction` pruned `PathTrie` update for single-block fast
    /// paths (`SingleEmptyFastCache` / `SingleSimpleTxFastCache`) when this handler
    /// is the sole committing/committed observer.
    ///
    /// Mutates the warm in-memory `PathTrie` directly, appends all dirty `[0xf1]`
    /// node upserts/deletes, the 34-byte `StateRoot`, and the optional
    /// `PREFIX_LOCAL_ROOT_INDEX` cursor straight into `raw_entries_out`, and returns
    /// a RAII handle whose [`DirectPrunedStateRootCommit::commit`] must run once the
    /// physical store commit succeeds. Returns `Ok(None)` without mutating state when
    /// any precondition is not satisfied so the caller falls back cleanly.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stage_direct_pruned_block<'h>(
        &'h self,
        height: u32,
        contract_mutations: &[(&[u8], Option<&[u8]>)],
        reverse_changes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        state_store: Option<Arc<dyn crate::state_service::StateStoreService>>,
        puts_out: &mut neo_storage::persistence::data_cache::RawWriteArena,
        deletes_out: &mut Vec<Vec<u8>>,
    ) -> Result<Option<DirectPrunedStateRootCommit<'h>>, StateServiceError> {
        if height == 0
            || !self.is_state_root_enabled()
            || self.full_state
            || self.is_catchup_mpt_deferred()
            || self.catchup_deferred_dirty.load(Ordering::Acquire)
            || self.has_async_pipeline.load(Ordering::Acquire)
            || self.has_flat_history.load(Ordering::Acquire)
            || self.event_sink.is_some()
            || self.profile_sink_registered()
        {
            return Ok(None);
        }
        if let Some(ref store) = state_store
            && store
                .validated_root_index_opt()
                .is_some_and(|max| height <= max)
        {
            return Ok(None);
        }

        let cache_enabled = self.node_cache_enabled.load(Ordering::Relaxed);
        let (prev_root, root_node, node_cache, mut scratch) = {
            let mut trie_state = self.trie_state.lock();
            if trie_state.pending_state_root.is_some() {
                return Ok(None);
            }
            if !trie_state.root_horizon_initialized {
                let scanned = Self::scan_highest_persisted_root_index(&self.store_cache);
                trie_state.highest_persisted_root_index = scanned;
                trie_state.root_horizon_initialized = true;
            }
            if trie_state
                .highest_persisted_root_index
                .is_some_and(|max| height <= max)
                || trie_state.current_root_index != Some(height - 1)
            {
                return Ok(None);
            }
            let Some(root_node) = trie_state.current_root_node.take() else {
                return Ok(None);
            };
            let node_cache = cache_enabled
                .then(|| trie_state.node_cache.as_ref().map(Arc::clone))
                .flatten();
            (
                trie_state.current_root.unwrap_or_else(UInt256::zero),
                root_node,
                node_cache,
                std::mem::take(&mut trie_state.scratch),
            )
        };

        let initial_puts_len = puts_out.len();
        let initial_deletes_len = deletes_out.len();
        let mut trie = PathTrie::from_root_node_and_scratch(
            Arc::clone(&self.node_store),
            root_node,
            &mut scratch,
        )
        .with_node_cache(node_cache)
        .with_verify_on_load(false);

        let empty_hash = Trie::<TrieNodeStore>::empty_root_hash();
        let apply_res: Result<UInt256, StateServiceError> = (|| {
            for &(key, val) in contract_mutations {
                match val {
                    Some(v) => trie
                        .put(key, v)
                        .map_err(|e| StateServiceError::new(format!("direct path MPT put: {e}")))?,
                    None => {
                        let _ = trie.delete(key).map_err(|e| {
                            StateServiceError::new(format!("direct path MPT delete: {e}"))
                        })?;
                    }
                }
            }
            let id_bytes = STATE_ROOT_STORAGE_ID.to_le_bytes();
            let key_prefix = [
                id_bytes[0],
                id_bytes[1],
                id_bytes[2],
                id_bytes[3],
                PREFIX_TRIE_NODE,
            ];
            let hash = trie
                .flush_dirty_with(&key_prefix, |k, v| match v {
                    Some(bytes) => puts_out.push(k, bytes),
                    None => deletes_out.push(k.to_vec()),
                })
                .map_err(|e| StateServiceError::new(format!("direct path MPT flush: {e}")))?;
            Ok(if hash.is_zero() { empty_hash } else { hash })
        })();

        let root_hash = match apply_res {
            Ok(h) => h,
            Err(err) => {
                puts_out.truncate(initial_puts_len);
                deletes_out.truncate(initial_deletes_len);
                let _ = trie.into_root_and_scratch(&mut scratch);
                self.trie_state.lock().scratch = scratch;
                return Err(err);
            }
        };
        let next_root_node = trie.into_root_and_scratch(&mut scratch);

        let state_root = StateRoot::new_current(height, root_hash);
        let mut local_root_staged = false;
        if let Some(ref store) = state_store {
            match store.stage_local_root_raw(&state_root) {
                Some(Some((cursor_key, cursor_val))) => {
                    puts_out.push(&cursor_key, &cursor_val);
                    local_root_staged = true;
                }
                Some(None) => {
                    local_root_staged = true;
                }
                None => {
                    // Backend doesn't support direct local-root staging: restore scratch cleanly
                    // and truncate staged raw entries (drop mutated `next_root_node` so fallback
                    // reloads from `prev_root`).
                    puts_out.truncate(initial_puts_len);
                    deletes_out.truncate(initial_deletes_len);
                    self.trie_state.lock().scratch = scratch;
                    return Ok(None);
                }
            }
        }

        let mut root_val = [0u8; 34];
        root_val[..32].copy_from_slice(state_root.root_hash.as_ref());
        root_val[32] = state_root.version;
        root_val[33] = 0;
        let root_key = state_root_record_raw_key(height);
        puts_out.push(&root_key, &root_val);

        Ok(Some(DirectPrunedStateRootCommit {
            handlers: self,
            state_store,
            prev_root,
            state_root,
            root_node: Some(next_root_node),
            scratch,
            reverse_changes,
            local_root_staged,
            committed: false,
        }))
    }
}

/// RAII commit guard for [`StateServiceCommitHandlers::stage_direct_pruned_block`].
pub(crate) struct DirectPrunedStateRootCommit<'h> {
    handlers: &'h StateServiceCommitHandlers,
    state_store: Option<Arc<dyn crate::state_service::StateStoreService>>,
    prev_root: UInt256,
    state_root: StateRoot,
    root_node: Option<neo_mpt::Node>,
    scratch: MptScratch,
    reverse_changes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    local_root_staged: bool,
    committed: bool,
}

impl DirectPrunedStateRootCommit<'_> {
    /// Finalizes the in-memory trie baseline, undo ring, and `StateStoreService`
    /// cursor after the atomic physical store commit succeeds.
    pub(crate) fn commit(mut self) {
        self.committed = true;
        let root_node = self.root_node.take();
        let height = self.state_root.index;
        let root_hash = self.state_root.root_hash;
        let (dehydrate_node, dehydrate_cache) = {
            let mut trie_state = self.handlers.trie_state.lock();
            trie_state.scratch = std::mem::take(&mut self.scratch);
            let total_blocks = trie_state.blocks_since_dehydration.saturating_add(1);
            let should_check = height.trailing_zeros() >= 6 || total_blocks >= 64;
            let needs_dehydration = should_check
                && root_node.as_ref().is_some_and(|node| {
                    node.exceeds_resolved_nodes(STATE_ROOT_NODE_CACHE_CAPACITY)
                });
            trie_state.blocks_since_dehydration = if should_check { 0 } else { total_blocks };
            trie_state.current_root = Some(root_hash);
            trie_state.current_root_index = Some(height);
            trie_state.highest_persisted_root_index = Some(
                trie_state
                    .highest_persisted_root_index
                    .map_or(height, |cur| cur.max(height)),
            );
            if needs_dehydration {
                trie_state.current_root_node = None;
                let cache = if self.handlers.node_cache_enabled.load(Ordering::Relaxed) {
                    trie_state.node_cache.clone()
                } else {
                    None
                };
                (root_node, cache)
            } else {
                trie_state.current_root_node = root_node;
                (None, None)
            }
        };

        if let Some(mut node) = dehydrate_node {
            if let Some(ref cache) = dehydrate_cache {
                let mut collapsed_nodes = Vec::new();
                node.dehydrate_beyond_depth_with_visitor(6, &mut |hash, collapsed| {
                    collapsed_nodes.push((hash, Arc::new(collapsed.to_cached_node(hash))));
                });
                cache.put_batch(collapsed_nodes);
            } else {
                node.dehydrate_beyond_depth(6);
            }
            let mut trie_state = self.handlers.trie_state.lock();
            if trie_state.current_root == Some(root_hash) && trie_state.current_root_node.is_none()
            {
                trie_state.current_root_node = Some(node);
            }
        }

        if self.local_root_staged
            && let Some(ref store) = self.state_store
        {
            let _ = store.on_local_root_committed(&self.state_root);
        }
        let reverse = std::mem::take(&mut self.reverse_changes);
        self.handlers
            .undo_ring
            .record_block(height, self.prev_root, root_hash, reverse);
    }
}

impl Drop for DirectPrunedStateRootCommit<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if self.local_root_staged
            && let Some(ref store) = self.state_store
        {
            store.discard_staged_local_root(self.state_root.index);
        }
        let mut trie_state = self.handlers.trie_state.lock();
        trie_state.scratch = std::mem::take(&mut self.scratch);
        // `root_node` was mutated in-place; drop it so the next block reopens cleanly
        // from the persisted `current_root`.
        let _ = self.root_node.take();
    }
}

enum StateRootBatch<'a> {
    OwnedMut(&'a mut Vec<(Vec<u8>, Option<Vec<u8>>)>),
    Borrowed(&'a [(Vec<u8>, Option<Vec<u8>>)]),
}

impl StateRootBatch<'_> {
    fn is_empty(&self) -> bool {
        match self {
            Self::OwnedMut(items) => items.is_empty(),
            Self::Borrowed(items) => items.is_empty(),
        }
    }
}
