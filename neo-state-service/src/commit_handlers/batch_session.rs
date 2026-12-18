use super::trie_stores::{BlockTrieNodeStore, STATE_ROOT_NODE_CACHE_CAPACITY};
use super::*;
use neo_cryptography::mpt_trie::Node;

/// Batch-scoped state-root commit session that keeps a single `Trie` open over
/// a batch's cumulative `PersistenceDataCache` across consecutive blocks.
///
/// Each block still computes its exact canonical `StateRoot(h)` and flushes all
/// dirty full-state MPT nodes directly into the cumulative snapshot (preserving
/// full historical proof generation at every height `h`), while amortizing:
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
    state_store: Option<Arc<dyn crate::StateStoreService>>,
    trie: Option<Trie<BlockTrieNodeStore<'s>>>,
    previous_root: Option<UInt256>,
    highest_persisted: Option<u32>,
    has_preexisting_state_root_staged: bool,
    last_state_root: Option<StateRoot>,
    blocks_applied: usize,
    crossed_dehydration_boundary: bool,
    local_root_staged: bool,
    finalized: bool,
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
    state_store: Option<Arc<dyn crate::StateStoreService>>,
    root_node: Option<Node>,
    scratch: MptScratch,
    last_state_root: Option<StateRoot>,
    blocks_applied: usize,
    crossed_dehydration_boundary: bool,
    local_root_staged: bool,
    finalized: bool,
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
    pub const fn is_state_root_enabled(&self) -> bool {
        self.state_root_enabled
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
        state_store: Option<Arc<dyn crate::StateStoreService>>,
        first_height: u32,
    ) -> Option<StateRootBatchSession<'h, 's>>
    where
        'h: 's,
    {
        if !self.state_root_enabled || self.profile_sink_registered() || self.event_sink.is_some() {
            return None;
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
        let root_node = root_node.unwrap_or_else(|| match previous_root {
            None => Node::new(),
            Some(root)
                if root.is_zero() || root == Trie::<BlockTrieNodeStore<'_>>::empty_root_hash() =>
            {
                Node::new()
            }
            Some(root) => Node::new_hash(root),
        });
        let trie = Trie::new_with_root_node_and_scratch(
            block_store,
            root_node,
            true,
            node_cache,
            &mut scratch,
        );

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
            crossed_dehydration_boundary: false,
            local_root_staged: false,
            finalized: false,
        })
    }
}

impl<'h, 's> StateRootBatchSession<'h, 's> {
    /// Applies one block's non-ledger contract storage `(raw_key, raw_value)` puts
    /// directly onto the open full-state MPT, flushes all dirty nodes for `height`
    /// into the cumulative snapshot, and stages the canonical 34-byte `StateRoot(height)`.
    ///
    /// Returns `Ok(false)` without mutating the trie if `height` collides with a
    /// concurrently observed validated root or existing staged root record, signaling
    /// the caller to fall back cleanly to the standard per-block commit path.
    pub fn advance_block_puts(
        &mut self,
        height: u32,
        puts: &[(&[u8], &[u8])],
    ) -> Result<bool, StateServiceError> {
        if self.highest_persisted.is_some_and(|max| height <= max) {
            return Ok(false);
        }
        if let Some(ref store) = self.state_store
            && store
                .validated_root_index_opt()
                .is_some_and(|max| height <= max)
        {
            return Ok(false);
        }
        let raw_root_key = state_root_record_raw_key(height);
        if self.has_preexisting_state_root_staged
            && self
                .snapshot
                .contains_state_root_key_cached(PREFIX_STATE_ROOT, &raw_root_key)
        {
            return Ok(false);
        }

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
            for &(key, value) in puts {
                trie.put_slice_in_place(key, value)
                    .map_err(|e| StateServiceError::new(format!("MPT update failed: {e}")))?;
            }
            trie.commit_with_parallelism(false)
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

        self.last_state_root = Some(state_root);
        self.highest_persisted = Some(height);
        self.blocks_applied += 1;
        if (height & 63) == 0 {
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
            if self.blocks_applied == 0 && trie_state.current_root_node.is_none() {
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
                node.dehydrate_beyond_depth_with_visitor(4, &mut |hash, collapsed| {
                    collapsed_nodes.push((hash, Arc::new(collapsed.to_cached_node(hash))));
                });
                cache.put_batch(collapsed_nodes);
            } else {
                node.dehydrate_beyond_depth(4);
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
