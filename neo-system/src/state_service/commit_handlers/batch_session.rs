use super::trie_stores::{BlockTrieNodeStore, STATE_ROOT_NODE_CACHE_CAPACITY};
use super::*;
use neo_mpt::Node;

enum BatchTrie<'s> {
    Hash(Trie<BlockTrieNodeStore<'s>>),
    Path(PathTrie<BlockTrieNodeStore<'s>>),
}

impl BatchTrie<'_> {
    fn put_slice_in_place(&mut self, key: &[u8], value: &[u8]) -> MptResult<()> {
        match self {
            Self::Hash(t) => t.put_slice_in_place(key, value),
            Self::Path(t) => t.put(key, value),
        }
    }

    fn apply_changes(
        &mut self,
        changes: &[(Vec<u8>, Option<Vec<u8>>)],
        parallel: bool,
    ) -> MptResult<()> {
        match self {
            Self::Hash(t) => t.apply_sorted_batch(changes, parallel),
            Self::Path(t) => t.apply_batch(changes),
        }
    }

    fn commit(&mut self, parallel: bool) -> MptResult<()> {
        match self {
            Self::Hash(t) => t.commit_with_parallelism(parallel),
            Self::Path(t) => {
                let _ = t.rehash_in_memory_with_parallelism(parallel)?;
                Ok(())
            }
        }
    }

    fn flush_deferred(&mut self) -> MptResult<()> {
        match self {
            Self::Hash(_) => Ok(()),
            Self::Path(t) => t.flush_dirty_nodes(),
        }
    }

    fn root_hash(&self) -> Option<UInt256> {
        match self {
            Self::Hash(t) => t.root_hash(),
            Self::Path(t) => t.root_hash(),
        }
    }

    fn into_root_node_and_scratch(self, scratch: &mut MptScratch) -> Node {
        match self {
            Self::Hash(t) => t.into_root_node_and_scratch(scratch),
            Self::Path(t) => t.into_root_and_scratch(scratch),
        }
    }
}

/// Batch-scoped state-root commit session that keeps a single `Trie` open over
/// a batch's cumulative `PersistenceDataCache` across consecutive blocks.
///
/// Each block still computes its exact canonical `StateRoot(h)` and flushes all
/// dirty MPT nodes directly into the cumulative snapshot, while amortizing:
/// - `trie_state` mutex locking (once at open, once at commit instead of 3x/block),
/// - `Arc<BlockTrieNodeStore>` and `Trie` setup (once per batch),
/// - `PREFIX_LOCAL_ROOT_INDEX` staging and `StateRootStore` commitment (once per batch),
/// - per-block logical overlay creation and double-copying of MPT nodes.
///
/// Dropping an unfinalized session rolls back any staged `local_root` marker
/// and restores `MptScratch` without advancing `trie_state.current_root`.
pub struct StateRootBatchSession<'h, 's> {
    handlers: &'h StateServiceCommitHandlers,
    snapshot: &'s PersistenceDataCache,
    state_store: Option<Arc<dyn crate::state_service::StateStoreService>>,
    trie: Option<BatchTrie<'s>>,
    previous_root: Option<UInt256>,
    highest_persisted: Option<u32>,
    has_preexisting_state_root_staged: bool,
    last_state_root: Option<StateRoot>,
    blocks_applied: usize,
    trie_mutated: bool,
    crossed_dehydration_boundary: bool,
    local_root_staged: bool,
    finalized: bool,
    /// Tracks the latest pre-block value for each key mutated within this pruned batch.
    batch_prev_values: Option<rustc_hash::FxHashMap<Vec<u8>, Option<Vec<u8>>>>,
    /// Reverse deltas accumulated per block until physical batch commit succeeds.
    pending_undo_blocks: Vec<PendingUndoBlock>,
    /// True once a non-contiguous folded height jump occurred in this session.
    folded_span_seen: bool,
}

impl std::fmt::Debug for StateRootBatchSession<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateRootBatchSession")
            .field("blocks_applied", &self.blocks_applied)
            .field("highest_persisted", &self.highest_persisted)
            .field("local_root_staged", &self.local_root_staged)
            .field("finalized", &self.finalized)
            .finish_non_exhaustive()
    }
}

/// Snapshot-detached commit handle produced by [`StateRootBatchSession::stage_and_detach`].
///
/// Holds no reference to the batch's `PersistenceDataCache` so the backing store
/// transaction can commit exclusively before [`Self::commit`] advances the
/// in-memory trie baseline and `StateStoreService::local_root_index`. Dropping
/// without calling [`Self::commit`] discards the staged local-root marker and
/// returns `MptScratch` cleanly.
pub struct StagedStateRootBatchCommit<'h> {
    handlers: &'h StateServiceCommitHandlers,
    state_store: Option<Arc<dyn crate::state_service::StateStoreService>>,
    root_node: Option<Node>,
    scratch: MptScratch,
    last_state_root: Option<StateRoot>,
    blocks_applied: usize,
    crossed_dehydration_boundary: bool,
    local_root_staged: bool,
    finalized: bool,
    pending_undo_blocks: Vec<PendingUndoBlock>,
    folded_span_seen: bool,
}

impl std::fmt::Debug for StagedStateRootBatchCommit<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedStateRootBatchCommit")
            .field("blocks_applied", &self.blocks_applied)
            .field("local_root_staged", &self.local_root_staged)
            .field("finalized", &self.finalized)
            .finish_non_exhaustive()
    }
}

impl StateServiceCommitHandlers {
    /// Returns whether state-root calculation is enabled on this handler.
    #[inline]
    #[must_use]
    pub fn is_state_root_enabled(&self) -> bool {
        self.state_root_enabled.load(Ordering::Acquire)
    }

    /// Enables or disables online state-root calculation across all clones of
    /// this handler (used to silence temporary `.ncsp` bootstrap verifiers
    /// once pre-P2P sync completes).
    pub fn set_state_root_enabled(&self, enabled: bool) {
        self.state_root_enabled.store(enabled, Ordering::Release);
    }

    /// Returns whether a direct validated-root event sink is attached.
    #[inline]
    #[must_use]
    pub fn has_event_sink(&self) -> bool {
        self.event_sink.is_some()
    }

    /// Attempts to open a batch-scoped state-root session over `snapshot` starting
    /// at `first_height`. Returns `None` when state-root calculation is disabled,
    /// profiling/event sinks are active, a pending single-block root exists, or
    /// `first_height` is not strictly above both local and validated root horizons.
    pub fn try_begin_batch_session<'h, 's>(
        &'h self,
        snapshot: &'s PersistenceDataCache,
        state_store: Option<Arc<dyn crate::state_service::StateStoreService>>,
        first_height: u32,
    ) -> Option<StateRootBatchSession<'h, 's>>
    where
        'h: 's,
    {
        if !self.is_state_root_enabled()
            || self.is_catchup_mpt_deferred()
            || (!self.full_state && self.catchup_deferred_dirty.load(Ordering::Acquire))
            || self.has_async_pipeline.load(Ordering::Acquire)
            || self.profile_sink_registered()
            || self.event_sink.is_some()
        {
            return None;
        }
        // In pruned mode (`full_state = false`), reject batch sessions across a height
        // gap (e.g. restart after deferred catch-up) before touching `current_root_node`,
        // forcing fallback to single-block atomic PathTrie rebuild.
        if !self.full_state && first_height > 0 {
            let cur = self.trie_state.lock().current_root_index;
            let effective = if cur.is_some() {
                cur
            } else {
                self.recoverable_local_root_index().ok().flatten()
            };
            if effective != Some(first_height - 1) {
                return None;
            }
        }
        if let Some(ref store) = state_store
            && store
                .validated_root_index_opt()
                .is_some_and(|max| first_height <= max)
        {
            return None;
        }

        let cache_enabled = self.node_cache_enabled.load(Ordering::Relaxed);
        let (previous_root, root_node, node_cache, mut scratch, highest_persisted) = {
            let mut trie_state = self.trie_state.lock();
            if trie_state.pending_state_root.is_some() {
                return None;
            }
            if !trie_state.root_horizon_initialized {
                let scanned = Self::scan_highest_persisted_root_index(&self.store_cache);
                trie_state.highest_persisted_root_index = scanned;
                trie_state.root_horizon_initialized = true;
            }
            if trie_state
                .highest_persisted_root_index
                .is_some_and(|max| first_height <= max)
            {
                return None;
            }
            if !self.full_state
                && first_height > 0
                && trie_state
                    .current_root_index
                    .is_some_and(|idx| idx.saturating_add(1) != first_height)
            {
                return None;
            }
            let node_cache = cache_enabled
                .then(|| trie_state.node_cache.as_ref().map(Arc::clone))
                .flatten();
            (
                trie_state.current_root,
                trie_state.current_root_node.take(),
                node_cache,
                std::mem::take(&mut trie_state.scratch),
                trie_state.highest_persisted_root_index,
            )
        };

        let block_store = Arc::new(BlockTrieNodeStore {
            persisted: self.node_store.as_ref(),
            snapshot,
        });
        let trie = if self.full_state {
            let root_node = root_node.unwrap_or_else(|| match previous_root {
                None => Node::new(),
                Some(root)
                    if root.is_zero()
                        || root == Trie::<BlockTrieNodeStore<'_>>::empty_root_hash() =>
                {
                    Node::new()
                }
                Some(root) => Node::new_hash(root),
            });
            BatchTrie::Hash(Trie::new_with_root_node_and_scratch(
                block_store,
                root_node,
                true,
                node_cache,
                &mut scratch,
            ))
        } else {
            let empty_hash = Trie::<BlockTrieNodeStore<'_>>::empty_root_hash();
            let path_trie = match root_node {
                Some(node) => PathTrie::from_root_node_and_scratch(block_store, node, &mut scratch)
                    .with_verify_on_load(false),
                None => match previous_root {
                    None => {
                        PathTrie::from_root_node_and_scratch(block_store, Node::new(), &mut scratch)
                            .with_verify_on_load(false)
                    }
                    Some(root) if root.is_zero() || root == empty_hash => {
                        PathTrie::from_root_node_and_scratch(block_store, Node::new(), &mut scratch)
                            .with_verify_on_load(false)
                    }
                    Some(root) => match PathTrie::open_verified(block_store, root) {
                        Ok(Some(pt)) => pt.with_verify_on_load(false),
                        _ => {
                            self.trie_state.lock().scratch = scratch;
                            return None;
                        }
                    },
                },
            }
            .with_node_cache(node_cache);
            self.trie_state.lock().scratch = scratch;
            BatchTrie::Path(path_trie)
        };

        let has_preexisting_state_root_staged =
            snapshot.has_state_root_prefix_staged(PREFIX_STATE_ROOT);
        Some(StateRootBatchSession {
            handlers: self,
            snapshot,
            state_store,
            trie: Some(trie),
            previous_root,
            highest_persisted,
            has_preexisting_state_root_staged,
            last_state_root: None,
            blocks_applied: 0,
            trie_mutated: false,
            crossed_dehydration_boundary: false,
            local_root_staged: false,
            finalized: false,
            batch_prev_values: (!self.full_state).then(rustc_hash::FxHashMap::default),
            pending_undo_blocks: Vec::new(),
            folded_span_seen: false,
        })
    }
}

impl<'h, 's> StateRootBatchSession<'h, 's> {
    /// Returns whether `height` is strictly above both persisted and validated
    /// state-root horizons and has no preexisting staged record in the snapshot.
    #[must_use]
    pub fn can_advance_height(&self, height: u32) -> bool {
        if self.highest_persisted.is_some_and(|max| height <= max) {
            return false;
        }
        if let Some(ref store) = self.state_store
            && store
                .validated_root_index_opt()
                .is_some_and(|max| height <= max)
        {
            return false;
        }
        let raw_root_key = state_root_record_raw_key(height);
        !(self.has_preexisting_state_root_staged
            && self
                .snapshot
                .contains_state_root_key_cached(PREFIX_STATE_ROOT, &raw_root_key))
    }

    /// Applies one block's non-ledger contract storage `(raw_key, raw_value)` puts
    /// directly onto the open MPT, flushes all dirty nodes for `height` into the
    /// cumulative snapshot, and stages the canonical 34-byte `StateRoot(height)`.
    ///
    /// Returns `Ok(false)` without mutating the trie if `height` collides with a
    /// concurrently observed validated root or existing staged root record, signaling
    /// the caller to fall back cleanly to the standard per-block commit path.
    pub fn advance_block_puts(
        &mut self,
        height: u32,
        puts: &[(&[u8], &[u8])],
    ) -> Result<bool, StateServiceError> {
        if !self.can_advance_height(height) {
            return Ok(false);
        }
        let raw_root_key = state_root_record_raw_key(height);

        let prev_idx = self
            .last_state_root
            .as_ref()
            .map(|r| r.index)
            .or(self.highest_persisted);
        let is_jump = prev_idx.is_some_and(|p| height > p.saturating_add(1))
            || (prev_idx.is_none() && height > 0);
        if is_jump {
            self.folded_span_seen = true;
        }
        let prev_root = self
            .last_state_root
            .as_ref()
            .map(|r| r.root_hash)
            .or(self.previous_root)
            .unwrap_or_else(UInt256::zero);
        let staged_reverse = if !self.folded_span_seen
            && let Some(ref mut prev_map) = self.batch_prev_values
        {
            let mut reverse = Vec::with_capacity(puts.len());
            for &(key, value) in puts {
                let prev = if let Some(slot) = prev_map.get_mut(key) {
                    slot.replace(value.to_vec())
                } else {
                    let sk = StorageKey::from_bytes(key);
                    let loaded = self
                        .snapshot
                        .try_get_backing(&sk)
                        .map(|item| item.value_bytes().into_owned());
                    prev_map.insert(key.to_vec(), Some(value.to_vec()));
                    loaded
                };
                reverse.push((key.to_vec(), prev));
            }
            if reverse.len() > 1 {
                reverse.reverse();
            }
            Some(reverse)
        } else {
            None
        };

        let root_hash = if puts.is_empty() {
            self.last_state_root
                .as_ref()
                .map(|r| r.root_hash)
                .or(self.previous_root)
                .unwrap_or_else(Trie::<BlockTrieNodeStore<'_>>::empty_root_hash)
        } else {
            let trie = self
                .trie
                .as_mut()
                .ok_or_else(|| StateServiceError::new("state-root batch session already closed"))?;
            self.trie_mutated = true;
            let parallel = puts.len() >= 64;
            for &(key, value) in puts {
                trie.put_slice_in_place(key, value)
                    .map_err(|e| StateServiceError::new(format!("MPT update failed: {e}")))?;
            }
            trie.commit(parallel)
                .map_err(|e| StateServiceError::new(format!("MPT commit failed: {e}")))?;
            trie.root_hash()
                .unwrap_or_else(Trie::<BlockTrieNodeStore<'_>>::empty_root_hash)
        };

        let state_root = StateRoot::new_current(height, root_hash);
        let mut root_val = [0u8; 34];
        root_val[..32].copy_from_slice(state_root.root_hash.as_ref());
        root_val[32] = state_root.version;
        root_val[33] = 0;
        self.snapshot
            .stage_bulk_raw_slice(&raw_root_key, &root_val)
            .map_err(|error| {
                StateServiceError::new(format!(
                    "failed to stage state root at index {height}: {error}"
                ))
            })?;

        if let Some(reverse) = staged_reverse {
            if self.handlers.has_flat_history.load(Ordering::Acquire) && root_hash != prev_root {
                stage_root_height_raw_in_snapshot(self.snapshot, &root_hash, height)?;
            }
            self.pending_undo_blocks
                .push((height, prev_root, root_hash, reverse));
        }
        self.last_state_root = Some(state_root);
        self.highest_persisted = Some(height);
        self.blocks_applied += 1;
        if height.trailing_zeros() >= 6 {
            self.crossed_dehydration_boundary = true;
        }
        Ok(true)
    }

    /// Applies one block's sorted, unique non-ledger contract storage changes
    /// (`Some(val)` upsert / `None` delete) directly onto the open MPT while
    /// keeping `PathTrie` dirty nodes buffered until batch commit.
    pub fn advance_block_changes(
        &mut self,
        height: u32,
        changes: &[(Vec<u8>, Option<Vec<u8>>)],
        allow_existing_validated_check: bool,
    ) -> Result<bool, StateServiceError> {
        if self.highest_persisted.is_some_and(|max| height <= max) {
            return Ok(false);
        }
        let fast_horizon_ok = self.can_advance_height(height);
        if !allow_existing_validated_check && !fast_horizon_ok {
            return Ok(false);
        }

        let prev_idx = self
            .last_state_root
            .as_ref()
            .map(|r| r.index)
            .or(self.highest_persisted);
        let is_jump = prev_idx.is_some_and(|p| height > p.saturating_add(1))
            || (prev_idx.is_none() && height > 0);
        if is_jump {
            self.folded_span_seen = true;
        }
        let prev_root = self
            .last_state_root
            .as_ref()
            .map(|r| r.root_hash)
            .or(self.previous_root)
            .unwrap_or_else(UInt256::zero);
        let staged_reverse = if !self.folded_span_seen
            && let Some(ref mut prev_map) = self.batch_prev_values
        {
            let mut reverse = Vec::with_capacity(changes.len());
            for (key, value) in changes {
                let prev = if let Some(slot) = prev_map.get_mut(key.as_slice()) {
                    std::mem::replace(slot, value.clone())
                } else {
                    let sk = StorageKey::from_bytes(key);
                    let loaded = self
                        .snapshot
                        .try_get_backing(&sk)
                        .map(|item| item.value_bytes().into_owned());
                    prev_map.insert(key.clone(), value.clone());
                    loaded
                };
                reverse.push((key.clone(), prev));
            }
            if reverse.len() > 1 {
                reverse.reverse();
            }
            Some(reverse)
        } else {
            None
        };

        let root_hash = if changes.is_empty() {
            self.last_state_root
                .as_ref()
                .map(|r| r.root_hash)
                .or(self.previous_root)
                .unwrap_or_else(Trie::<BlockTrieNodeStore<'_>>::empty_root_hash)
        } else {
            let trie = self
                .trie
                .as_mut()
                .ok_or_else(|| StateServiceError::new("state-root batch session already closed"))?;
            self.trie_mutated = true;
            let parallel = changes.len() >= 64;
            trie.apply_changes(changes, parallel)
                .map_err(|e| StateServiceError::new(format!("MPT batch update failed: {e}")))?;
            trie.commit(parallel)
                .map_err(|e| StateServiceError::new(format!("MPT commit failed: {e}")))?;
            trie.root_hash()
                .unwrap_or_else(Trie::<BlockTrieNodeStore<'_>>::empty_root_hash)
        };

        let state_root = StateRoot::new_current(height, root_hash);
        let raw_root_key = state_root_record_raw_key(height);
        if fast_horizon_ok {
            let mut root_val = [0u8; 34];
            root_val[..32].copy_from_slice(state_root.root_hash.as_ref());
            root_val[32] = state_root.version;
            root_val[33] = 0;
            self.snapshot
                .stage_bulk_raw_slice(&raw_root_key, &root_val)
                .map_err(|error| {
                    StateServiceError::new(format!(
                        "failed to stage state root at index {height}: {error}"
                    ))
                })?;
        } else {
            let key = state_root_record_key(height);
            if let Some(existing) = self.snapshot.try_get_uncached(&key) {
                let decoded =
                    deserialize_state_root_record(height, existing.value()).ok_or_else(|| {
                        StateServiceError::new(format!(
                            "corrupt existing state root at height {height}"
                        ))
                    })?;
                if decoded.version != state_root.version
                    || decoded.root_hash != state_root.root_hash
                {
                    return Err(StateServiceError::new(format!(
                        "state root conflict at height {height}: existing {} != computed {}",
                        decoded.root_hash, state_root.root_hash
                    )));
                }
                if decoded.witness.is_none() {
                    self.snapshot
                        .try_update(
                            key,
                            StorageItem::from_bytes(serialize_state_root_record(&state_root)),
                        )
                        .map_err(|e| StateServiceError::new(format!("update state root: {e}")))?;
                }
            } else {
                let mut root_val = [0u8; 34];
                root_val[..32].copy_from_slice(state_root.root_hash.as_ref());
                root_val[32] = state_root.version;
                root_val[33] = 0;
                self.snapshot
                    .stage_bulk_raw_slice(&raw_root_key, &root_val)
                    .map_err(|e| StateServiceError::new(format!("stage state root: {e}")))?;
            }
        }

        if let Some(reverse) = staged_reverse {
            if self.handlers.has_flat_history.load(Ordering::Acquire) && root_hash != prev_root {
                stage_root_height_raw_in_snapshot(self.snapshot, &root_hash, height)?;
            }
            self.pending_undo_blocks
                .push((height, prev_root, root_hash, reverse));
        }
        self.last_state_root = Some(state_root);
        self.highest_persisted = Some(height);
        self.blocks_applied += 1;
        if height.trailing_zeros() >= 6 {
            self.crossed_dehydration_boundary = true;
        }
        Ok(true)
    }

    /// Stages the single final `PREFIX_LOCAL_ROOT_INDEX` cursor into the cumulative
    /// snapshot and detaches from the snapshot borrow, returning a RAII handle whose
    /// [`StagedStateRootBatchCommit::commit`] must be called after physical commit.
    pub fn stage_and_detach(mut self) -> Result<StagedStateRootBatchCommit<'h>, StateServiceError> {
        if !self.local_root_staged
            && let (Some(last_root), Some(store)) = (&self.last_state_root, &self.state_store)
        {
            if !store.stage_local_root(last_root, self.snapshot) {
                return Err(StateServiceError::new(format!(
                    "failed to stage local state root cursor at index {}",
                    last_root.index
                )));
            }
            self.local_root_staged = true;
        }
        // Flush deferred trie writes BEFORE marking `self.finalized = true` so
        // an I/O or MPT error runs `Drop` cleanup (discarding staged local root
        // and returning `MptScratch` to the pool).
        if self.trie_mutated
            && let Some(trie) = self.trie.as_mut()
        {
            trie.flush_deferred()
                .map_err(|e| StateServiceError::new(format!("MPT batch flush failed: {e}")))?;
        }
        self.finalized = true;
        let mut scratch = MptScratch::new();
        let root_node = self
            .trie
            .take()
            .map(|trie| trie.into_root_node_and_scratch(&mut scratch));
        Ok(StagedStateRootBatchCommit {
            handlers: self.handlers,
            state_store: self.state_store.take(),
            root_node,
            scratch,
            last_state_root: self.last_state_root.take(),
            blocks_applied: self.blocks_applied,
            crossed_dehydration_boundary: self.crossed_dehydration_boundary,
            local_root_staged: self.local_root_staged,
            finalized: false,
            pending_undo_blocks: std::mem::take(&mut self.pending_undo_blocks),
            folded_span_seen: self.folded_span_seen,
        })
    }

    /// Convenience helper for mid-batch handoff to canonical single-block execution:
    /// stages the local-root cursor and immediately commits the in-memory baseline
    /// so subsequent blocks in the same batch see the updated warm root node.
    pub fn finish_for_handoff(self) -> Result<(), StateServiceError> {
        let staged = self.stage_and_detach()?;
        staged.commit();
        Ok(())
    }
}

impl Drop for StateRootBatchSession<'_, '_> {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        if self.local_root_staged
            && let (Some(store), Some(root)) = (&self.state_store, &self.last_state_root)
        {
            store.discard_staged_local_root(root.index);
        }
        if let Some(trie) = self.trie.take() {
            let mut trie_state = self.handlers.trie_state.lock();
            let root_node = trie.into_root_node_and_scratch(&mut trie_state.scratch);
            if !self.trie_mutated
                && self.blocks_applied == 0
                && trie_state.current_root_node.is_none()
            {
                trie_state.current_root_node = Some(root_node);
            }
        }
    }
}

impl StagedStateRootBatchCommit<'_> {
    /// Finalizes the staged batch after physical commit succeeds: returns the warm
    /// root node and `MptScratch` to `handlers` and advances `local_root_index`.
    pub fn commit(mut self) {
        self.finalized = true;
        let Some(last_root) = self.last_state_root.take() else {
            let mut trie_state = self.handlers.trie_state.lock();
            trie_state.scratch = std::mem::take(&mut self.scratch);
            if trie_state.current_root_node.is_none() {
                trie_state.current_root_node = self.root_node.take();
            }
            return;
        };

        let root_node = self.root_node.take();
        let (dehydrate_node, dehydrate_cache) = {
            let mut trie_state = self.handlers.trie_state.lock();
            trie_state.scratch = std::mem::take(&mut self.scratch);
            let total_blocks = trie_state
                .blocks_since_dehydration
                .saturating_add(self.blocks_applied);
            let should_check = self.crossed_dehydration_boundary || total_blocks >= 64;
            let needs_dehydration = should_check
                && root_node.as_ref().is_some_and(|node| {
                    node.exceeds_resolved_nodes(STATE_ROOT_NODE_CACHE_CAPACITY)
                });
            trie_state.blocks_since_dehydration = if should_check { 0 } else { total_blocks };
            trie_state.current_root = Some(last_root.root_hash);
            trie_state.current_root_index = Some(last_root.index);
            trie_state.highest_persisted_root_index = Some(
                trie_state
                    .highest_persisted_root_index
                    .map_or(last_root.index, |cur| cur.max(last_root.index)),
            );
            trie_state.root_horizon_initialized = true;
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
            if trie_state.current_root == Some(last_root.root_hash)
                && trie_state.current_root_node.is_none()
            {
                trie_state.current_root_node = Some(node);
            }
        }

        if self.local_root_staged
            && let Some(ref store) = self.state_store
        {
            let _ = store.on_local_root_committed(&last_root);
        }
        let flat_history = self.handlers.flat_history();
        let pending_undo = std::mem::take(&mut self.pending_undo_blocks);
        if flat_history.is_some() && !pending_undo.is_empty() {
            let records: Vec<neo_storage::persistence::providers::static_file::FlatHistoryRecord> =
                pending_undo
                    .iter()
                    .map(|(undo_height, prev_root, new_root, reverse_changes)| {
                        neo_storage::persistence::providers::static_file::FlatHistoryRecord {
                            height: *undo_height,
                            prev_root: prev_root.to_array(),
                            new_root: new_root.to_array(),
                            reverse_changes: reverse_changes.clone(),
                        }
                    })
                    .collect();
            let durable = pending_undo.len() == 1;
            self.handlers
                .append_or_stage_flat_history_records(records, durable);
        }
        for (undo_height, prev_root, new_root, reverse_changes) in pending_undo {
            self.handlers
                .undo_ring
                .record_block(undo_height, prev_root, new_root, reverse_changes);
        }
        if self.folded_span_seen {
            self.handlers.detach_flat_history();
            self.handlers.undo_ring.clear();
        }
    }
}

impl Drop for StagedStateRootBatchCommit<'_> {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        if self.local_root_staged
            && let (Some(store), Some(root)) = (&self.state_store, &self.last_state_root)
        {
            store.discard_staged_local_root(root.index);
        }
        let mut trie_state = self.handlers.trie_state.lock();
        trie_state.scratch = std::mem::take(&mut self.scratch);
        if self.blocks_applied == 0 && trie_state.current_root_node.is_none() {
            trie_state.current_root_node = self.root_node.take();
        }
    }
}
