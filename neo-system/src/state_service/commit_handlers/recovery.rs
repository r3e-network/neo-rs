use super::*;
use crate::state_service::services::StateStoreService;
impl StateServiceCommitHandlers {
    /// Returns the root hash of the most recently persisted state trie.
    pub fn current_root_hash(&self) -> Option<UInt256> {
        if self.has_async_pipeline.load(Ordering::Acquire)
            && let Some(pipeline) = self.async_pipeline.lock().as_ref()
        {
            return pipeline.stats().last_root_hash;
        }
        self.trie_state.lock().current_root
    }

    /// Returns `(tip_root_and_height, undo_ring, flat_history)` atomically for
    /// historical proof/state reconstruction without `0xf0` hash-keyed trie nodes.
    pub fn history_context(
        &self,
    ) -> (
        Option<(UInt256, u32)>,
        &Arc<crate::state_service::undo_ring::StateUndoRing>,
        Option<Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>>,
    ) {
        let tip = if self.has_async_pipeline.load(Ordering::Acquire) {
            self.async_pipeline.lock().as_ref().and_then(|p| {
                let s = p.stats();
                s.last_root_hash.zip(s.computed_height)
            })
        } else {
            let ts = self.trie_state.lock();
            ts.current_root.zip(ts.current_root_index)
        };
        (tip, &self.undo_ring, self.flat_history())
    }

    /// Returns the persisted state-root record for `index`, if any.
    ///
    /// Records are readable immediately after persistence (through the shared
    /// store cache) and after restart (through the underlying store).
    pub fn get_state_root(&self, index: u32) -> Option<StateRoot> {
        read_state_root_record(&self.store_cache, index)
            .ok()
            .flatten()
    }

    /// Re-seeds the incremental trie baseline from persisted state-root records.
    ///
    /// After a restart the handler has no in-memory root, but root records and
    /// trie nodes persisted by earlier runs live in the store. Recovery adopts
    /// **only the locally committed root**:
    ///
    /// 1. the durable local cursor (`PREFIX_LOCAL_ROOT_INDEX`) names the last
    ///    height whose block this node actually committed, so an unsigned root
    ///    that arrived from the network for a block that does not exist locally
    ///    can never be adopted (S-1);
    /// 2. without a cursor (databases written before cursors existed) the
    ///    highest *unsigned* record is used, because only a record without a
    ///    witness proves this node computed the root itself;
    /// 3. the root's backing trie node must exist locally, otherwise extending
    ///    the trie would silently start from state that is not here.
    ///
    /// Returns the block index of the recovered root, or `None` when no valid
    /// local records exist.
    pub fn recover_from_storage(&self) -> Result<Option<u32>, StateServiceError> {
        let Some(index) = self.recoverable_local_root_index()? else {
            let highest = Self::scan_highest_persisted_root_index(&self.store_cache);
            {
                let mut trie_state = self.trie_state.lock();
                trie_state.current_root = None;
                trie_state.current_root_index = None;
                trie_state.current_root_node = None;
                trie_state.pending_state_root = None;
                trie_state.pending_root_node = None;
                trie_state.highest_persisted_root_index = highest;
                trie_state.root_horizon_initialized = true;
            }
            debug!(
                target: "neo::state_service",
                "no locally committed state roots found; starting from an empty trie"
            );
            return Ok(None);
        };

        let root = read_state_root_record(&self.store_cache, index)
            .map_err(StateServiceError::new)?
            .ok_or_else(|| {
                StateServiceError::new(format!(
                    "cannot recover state root: local progress names height {index} but no record is persisted"
                ))
            })?;

        if root.version != CURRENT_VERSION {
            return Err(StateServiceError::new(format!(
                "cannot recover state root: unsupported version {} at height {index}",
                root.version
            )));
        }

        self.ensure_root_node_is_durable(&root.root_hash, index)?;
        let highest = Self::scan_highest_persisted_root_index(&self.store_cache)
            .map_or(index, |cur| cur.max(index));

        {
            let mut trie_state = self.trie_state.lock();
            trie_state.current_root = Some(root.root_hash);
            trie_state.current_root_index = Some(index);
            // Recovery deliberately starts from a HashNode. Only a root whose nodes
            // are known durable may become a warm baseline.
            trie_state.current_root_node = None;
            trie_state.pending_root_node = None;
            trie_state.highest_persisted_root_index = Some(highest);
            trie_state.root_horizon_initialized = true;
        }
        debug!(
            target: "neo::state_service",
            index,
            root = %root.root_hash,
            "recovered state root baseline from storage"
        );
        Ok(Some(index))
    }

    pub(crate) fn scan_highest_persisted_root_index(store_cache: &StoreCache) -> Option<u32> {
        const BATCH: usize = 64;
        let prefix = StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_STATE_ROOT]);
        let mut cursor: Option<StorageKey> = None;
        loop {
            let rows = neo_storage::persistence::ReadOnlyStore::seek_limited(
                store_cache,
                Some(&prefix),
                cursor.as_ref(),
                SeekDirection::Backward,
                BATCH,
            );
            let row_count = rows.len();
            for (key, _) in rows {
                let raw = key.key();
                if raw.len() == 5 && raw[0] == PREFIX_STATE_ROOT {
                    return Some(u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]));
                }
                cursor = Some(key);
            }
            if row_count < BATCH {
                break;
            }
        }
        None
    }

    pub(crate) fn recoverable_local_root_index_from_cache(
        store_cache: &StoreCache,
    ) -> Result<Option<u32>, StateServiceError> {
        if let Some(index) = read_local_root_cursor(store_cache)? {
            return Ok(Some(index));
        }

        const BATCH: usize = 64;
        let prefix_key = StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_STATE_ROOT]);
        let mut cursor: Option<StorageKey> = None;
        loop {
            let rows = neo_storage::persistence::ReadOnlyStore::seek_limited(
                store_cache,
                Some(&prefix_key),
                cursor.as_ref(),
                SeekDirection::Backward,
                BATCH,
            );
            let row_count = rows.len();
            for (key, item) in rows {
                let raw = key.key();
                if raw.len() == 5 && raw[0] == PREFIX_STATE_ROOT {
                    let index = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]);
                    match deserialize_state_root_record(index, item.value()) {
                        None => {
                            warn!(
                                target: "neo::state_service",
                                index,
                                "skipping malformed persisted state root record"
                            );
                        }
                        Some(record) if record.witness.is_none() => return Ok(Some(index)),
                        Some(_) => {}
                    }
                }
                cursor = Some(key);
            }
            if row_count < BATCH {
                break;
            }
        }
        Ok(None)
    }

    /// Returns the height whose root may be adopted at startup.
    ///
    /// The local cursor wins unconditionally: it is the only durable proof that
    /// the block backing the root was committed here. The legacy scan uses bounded
    /// backward seeks and considers unsigned records only.
    pub(super) fn recoverable_local_root_index(&self) -> Result<Option<u32>, StateServiceError> {
        Self::recoverable_local_root_index_from_cache(self.store_cache.as_ref())
    }

    /// Fails unless the root node of `root_hash` is present in the local store.
    ///
    /// A root record can be persisted without its trie (a network root, a
    /// partially written batch, or pruned history). Adopting such a root makes
    /// every later trie operation fail or, worse, extend a nonexistent state.
    fn ensure_root_node_is_durable(
        &self,
        root_hash: &UInt256,
        index: u32,
    ) -> Result<(), StateServiceError> {
        // An empty MPT trie has no stored node in the DB; its canonical root hash
        // is `Hash256([NodeType::Empty])` (matching C# `Trie.Root.Hash`).
        if *root_hash == Trie::<TrieNodeStore>::empty_root_hash() {
            return Ok(());
        }
        if !self.full_state {
            let verified = PathTrie::open_verified(Arc::clone(&self.node_store), *root_hash)
                .map_err(|e| {
                    StateServiceError::new(format!(
                        "cannot recover path state root: failed to read trie root {root_hash} for height {index}: {e}"
                    ))
                })?
                .is_some();
            if !verified {
                return Err(StateServiceError::new(format!(
                    "cannot recover path state root: path trie root {root_hash} for height {index} is missing or mismatched"
                )));
            }
            return Ok(());
        }
        // The node-key layout belongs to `neo-cryptography`'s trie module; the state
        // service only namespaces whatever key the trie uses.
        let node = self
            .node_store
            .try_get(&node_key(root_hash))
            .map_err(|e| {
                StateServiceError::new(format!(
                    "cannot recover state root: failed to read trie node {root_hash} for height {index}: {e}"
                ))
            })?;
        if node.is_none() {
            return Err(StateServiceError::new(format!(
                "cannot recover state root: trie node {root_hash} for height {index} is missing from local storage"
            )));
        }
        Ok(())
    }

    /// Rolls back uncommitted state changes.
    ///
    /// This clears any pending state root that was computed but not yet
    /// persisted, typically called when block commit fails or is cancelled.
    /// The trie baseline is untouched (it only advances on successful
    /// persistence), so the next block re-derives its root from the last
    /// confirmed state.
    ///
    /// # Reference
    /// C# Neo StateService: rollback clears pending state changes
    pub fn rollback(&self) -> Result<(), StateServiceError> {
        if !self.is_state_root_enabled() {
            return Ok(());
        }

        debug!(
            target: "neo::state_service",
            "rolling back pending state root"
        );

        // Discard every representation of the speculative block. The committed
        // hash and warm root remain untouched and still describe durable state.
        {
            let mut trie_state = self.trie_state.lock();
            trie_state.pending_state_root = None;
            trie_state.pending_root_node = None;
        }
        if self.has_pending_changes.swap(false, Ordering::AcqRel) {
            *self.pending_changes.lock() = None;
        }
        *self.pending_undo.lock() = None;
        *self.pending_async_work.lock() = None;

        Ok(())
    }

    /// Finalizes a root whose record and MPT nodes committed with the block.
    ///
    /// The committed phase performs no storage writes: it only consumes the
    /// pending value, advances the in-memory trie baseline and returns the root
    /// for event publication.
    #[cfg(test)]
    pub(super) fn persist_pending_state_root(
        &self,
        index: u32,
    ) -> Result<Option<StateRoot>, StateServiceError> {
        self.persist_pending_state_root_with_durability(index, true)
    }

    pub(super) fn persist_pending_state_root_with_durability(
        &self,
        index: u32,
        durable_history: bool,
    ) -> Result<Option<StateRoot>, StateServiceError> {
        let (state_root, root_node, dehydrate_cache, detach_history) = {
            let mut trie_state = self.trie_state.lock();
            let state_root = trie_state.pending_state_root.take();
            let root_node = trie_state.pending_root_node.take();
            let detach_history = std::mem::take(&mut trie_state.pending_folded_span_detached);
            let Some(state_root) = state_root else {
                return Ok(None);
            };
            if state_root.index != index {
                warn!(
                    target: "neo::state_service",
                    expected_index = index,
                    actual_index = state_root.index,
                    "state root index mismatch, skipping committed notification"
                );
                return Ok(None);
            }

            // Keep warm-root memory bounded on long syncs by collapsing deep cold
            // subtrees into HashNodes whenever resolved count or periodic check triggers.
            let should_check_dehydration =
                index.trailing_zeros() >= 6 || trie_state.blocks_since_dehydration >= 64;
            let needs_dehydration = should_check_dehydration
                && root_node.as_ref().is_some_and(|node| {
                    node.exceeds_resolved_nodes(super::trie_stores::STATE_ROOT_NODE_CACHE_CAPACITY)
                });
            if should_check_dehydration {
                trie_state.blocks_since_dehydration = 0;
            } else {
                trie_state.blocks_since_dehydration += 1;
            }
            if needs_dehydration {
                // Advance the committed root horizon under the lock BEFORE releasing it
                // for dehydration so concurrent block commits or recovery never read a stale root.
                trie_state.current_root = Some(state_root.root_hash);
                trie_state.current_root_index = Some(state_root.index);
                trie_state.current_root_node = None;
                trie_state.highest_persisted_root_index = Some(
                    trie_state
                        .highest_persisted_root_index
                        .map_or(state_root.index, |cur| cur.max(state_root.index)),
                );
                trie_state.root_horizon_initialized = true;
                let cache = if self.node_cache_enabled.load(Ordering::Relaxed) {
                    trie_state.node_cache.clone()
                } else {
                    None
                };
                (state_root, root_node, cache, detach_history)
            } else {
                // Fast path: no dehydration, so the committed baseline advances
                // under the same lock that consumed the pending root.
                trie_state.current_root = Some(state_root.root_hash);
                trie_state.current_root_index = Some(state_root.index);
                trie_state.current_root_node = root_node;
                trie_state.highest_persisted_root_index = Some(
                    trie_state
                        .highest_persisted_root_index
                        .map_or(state_root.index, |cur| cur.max(state_root.index)),
                );
                trie_state.root_horizon_initialized = true;
                (state_root, None, None, detach_history)
            }
        };

        if root_node.is_some() {
            let root_node = root_node.map(|mut node| {
                if let Some(ref cache) = dehydrate_cache {
                    let mut collapsed_nodes = Vec::new();
                    node.dehydrate_beyond_depth_with_visitor(6, &mut |hash, collapsed| {
                        collapsed_nodes.push((hash, Arc::new(collapsed.to_cached_node(hash))));
                    });
                    cache.put_batch(collapsed_nodes);
                } else {
                    node.dehydrate_beyond_depth(6);
                }
                node
            });
            let mut trie_state = self.trie_state.lock();
            if trie_state.current_root == Some(state_root.root_hash) {
                trie_state.current_root_node = root_node;
            }
        }

        if detach_history {
            let _ = self.pending_undo.lock().take();
            self.detach_flat_history();
            self.undo_ring.clear();
        } else if let Some((undo_height, prev_root, new_root, reverse_changes)) =
            self.pending_undo.lock().take()
            && undo_height == state_root.index
            && new_root == state_root.root_hash
        {
            if self.has_flat_history.load(Ordering::Acquire) {
                let record = neo_storage::persistence::providers::static_file::FlatHistoryRecord {
                    height: undo_height,
                    prev_root: prev_root.to_array(),
                    new_root: new_root.to_array(),
                    reverse_changes: reverse_changes.clone(),
                };
                self.append_or_stage_flat_history_records(vec![record], durable_history);
            }
            self.undo_ring
                .record_block(undo_height, prev_root, new_root, reverse_changes);
        }

        debug!(
            target: "neo::state_service",
            index,
            root_hash = %state_root.root_hash,
            "committed state root finalized"
        );

        if !self.full_state {
            self.catchup_deferred_dirty.store(false, Ordering::Release);
            self.catchup_defer_mpt.store(false, Ordering::Release);
        }
        Ok(Some(state_root))
    }

    /// Stages the local-root cursor in the same snapshot as the block and root record.
    pub(super) fn stage_local_root_progress(
        &self,
        state_store: Option<&Arc<dyn StateStoreService>>,
        snapshot: &PersistenceDataCache,
        root: Option<(u32, UInt256)>,
    ) -> Result<(), StateServiceError> {
        let Some(state_store) = state_store else {
            // Direct embedders without a system context (or without a
            // registered state store) retain the post-commit fallback in
            // StateRootStore::accept_local_root.
            return Ok(());
        };
        let (index, root_hash) =
            root.ok_or_else(|| StateServiceError::new("missing pending local state root"))?;
        let state_root = StateRoot::new_current(index, root_hash);
        if state_store.stage_local_root(&state_root, snapshot) {
            Ok(())
        } else {
            Err(StateServiceError::new(format!(
                "failed to stage local-root cursor at height {}",
                state_root.index
            )))
        }
    }

    /// Removes the in-memory staged marker when the block transaction aborts.
    pub(super) fn discard_staged_local_root(
        &self,
        context: Option<&dyn StateCommitContext>,
        index: u32,
    ) {
        if let Some(context) = context
            && let Ok(Some(state_store)) = context.state_store()
        {
            state_store.discard_staged_local_root(index);
        }
    }

    /// Notifies downstream consumers that a validated state root was persisted.
    ///
    /// Channels, in order:
    /// 1. the injected event sink (embedding/test seam),
    /// 2. the `NeoSystemContext` actor event stream plus its registered
    ///    `StateStoreService` (production wiring),
    /// 3. a warning when neither channel is available — never a silent skip.
    pub(super) fn announce_validated_root(
        &self,
        context: Option<&dyn StateCommitContext>,
        index: u32,
        state_root: &StateRoot,
    ) {
        let event = ValidatedRootPersisted { index };

        if let Some(sink) = &self.event_sink {
            sink(event.clone());
        }

        if let Some(context) = context {
            // Keep the registered state store service in sync with the new root.
            match context.state_store() {
                Ok(Some(state_store)) => {
                    let accepted = if state_root.witness.is_none() {
                        state_store.on_local_root_committed(state_root)
                    } else {
                        state_store.on_new_state_root(state_root.clone())
                    };
                    if !accepted {
                        warn!(
                            target: "neo::state_service",
                            index,
                            "state store service rejected the persisted state root"
                        );
                    }
                }
                Ok(None) => {
                    debug!(
                        target: "neo::state_service",
                        index,
                        "no state store service registered; skipping on_new_state_root notification"
                    );
                }
                Err(err) => {
                    warn!(
                        target: "neo::state_service",
                        index,
                        error = ?err,
                        "failed to resolve the state store service"
                    );
                }
            }
            context.publish_validated_root_persisted(event);
        } else if self.event_sink.is_none() {
            warn!(
                target: "neo::state_service",
                index,
                "ValidatedRootPersisted dropped: no event sink attached and the system context could not be resolved"
            );
        }
    }
}
