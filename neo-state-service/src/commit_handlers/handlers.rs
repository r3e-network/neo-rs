use super::trie_stores::{BlockTrieNodeStore, STATE_ROOT_NODE_CACHE_CAPACITY};
use super::*;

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
            state_root_enabled,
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
        })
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
        let (cache, (warm_root_nodes, warm_root_estimated_bytes)) = {
            let trie_state = self.trie_state.lock();
            (
                trie_state.node_cache.clone(),
                trie_state
                    .current_root_node
                    .as_ref()
                    .map_or((0, 0), neo_cryptography::Node::resolved_retention_stats),
            )
        };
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
        validated_store: Option<&dyn crate::StateStoreService>,
    ) -> Result<Option<(u32, UInt256)>, StateServiceError> {
        if !self.state_root_enabled {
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
            )
        };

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
        let change_extraction = extraction_started.map(|started| started.elapsed());
        let mpt_started = profile_sink.as_ref().map(|_| Instant::now());
        let (staged_changes_for_commit, root_hash, root_node, returned_changes) =
            if retain_pending_changes {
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
            .map(crate::StateStoreService::validated_root_index_opt)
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
        if let Some(changes) = staged_changes_for_commit {
            *self.pending_changes.lock() = Some(changes);
            self.has_pending_changes.store(true, Ordering::Release);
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
        }
        if let (Some(sink), Some(change_extraction), Some(mpt)) =
            (profile_sink, change_extraction, mpt)
        {
            sink(StateRootCommitProfile {
                change_extraction,
                mpt,
                mpt_detail: mpt_profile
                    .as_deref()
                    .map(MptProfile::snapshot)
                    .unwrap_or_default(),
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
        root_node: Option<neo_cryptography::mpt_trie::Node>,
        node_cache: Option<Arc<GlobalNodeCache>>,
        scratch: &mut MptScratch,
        changes: StateRootBatch<'_>,
        profile: Option<Arc<MptProfile>>,
        parallel_hash: bool,
    ) -> Result<(UInt256, neo_cryptography::mpt_trie::Node), StateServiceError> {
        if changes.is_empty() {
            return match previous_root {
                Some(previous_root) => {
                    let root_node = root_node.unwrap_or_else(|| {
                        if previous_root.is_zero()
                            || previous_root == Trie::<BlockTrieNodeStore<'_>>::empty_root_hash()
                        {
                            neo_cryptography::mpt_trie::Node::new()
                        } else {
                            neo_cryptography::mpt_trie::Node::new_hash(previous_root)
                        }
                    });
                    Ok((previous_root, root_node))
                }
                None => Ok((
                    Trie::<BlockTrieNodeStore<'_>>::empty_root_hash(),
                    neo_cryptography::mpt_trie::Node::new(),
                )),
            };
        }

        let block_store = Arc::new(BlockTrieNodeStore {
            persisted: self.node_store.as_ref(),
            snapshot,
        });
        // The baseline root node is moved out of the committed state and put back
        // only when this block commits. Trie updates detach shared Arc subtrees
        // copy-on-write, so historical roots stay immutable; on abort or rollback
        // the baseline is rebuilt lazily from the persisted previous root.
        let root_node = root_node.unwrap_or_else(|| match previous_root {
            None => neo_cryptography::mpt_trie::Node::new(),
            Some(root)
                if root.is_zero() || root == Trie::<BlockTrieNodeStore<'_>>::empty_root_hash() =>
            {
                neo_cryptography::mpt_trie::Node::new()
            }
            Some(root) => neo_cryptography::mpt_trie::Node::new_hash(root),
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
