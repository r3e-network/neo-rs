use super::*;
impl PersistenceDataCache {
    /// Creates a new PersistenceDataCache with an optional backing store.
    pub fn new_with_store(
        read_only: bool,
        store_get: Option<Arc<StoreGetFn>>,
        store_find: Option<Arc<StoreFindFn>>,
    ) -> Self {
        Self::new_with_config(read_only, store_get, store_find, DataCacheConfig::default())
    }

    /// Creates a new PersistenceDataCache with configuration and optional backing store.
    pub fn new_with_config(
        read_only: bool,
        store_get: Option<Arc<StoreGetFn>>,
        store_find: Option<Arc<StoreFindFn>>,
        mut config: DataCacheConfig,
    ) -> Self {
        // Prefetch cannot be switched on by a configuration that asks for an
        // unbounded scan: the limits are clamped into the hard ceilings before
        // they are stored, whichever source produced them.
        if config.prefetch.enabled {
            config.prefetch = config.prefetch.sanitized();
        }
        let read_cache = if config.enable_read_cache {
            Some(Arc::new(ReadCache::new(config.read_cache_config)))
        } else {
            None
        };
        let hot_key_cache = config.enable_hot_key_cache.then(|| {
            Arc::new(HotKeyCache::new(
                config.hot_key_cache_capacity,
                HOT_KEY_CACHE_SHARDS,
            ))
        });

        let prefetch_enabled = config.prefetch.enabled;
        let window_cap = prefetch_window_capacity(&config);

        Self {
            state: Arc::new(RwLock::new(InnerState::new())),
            read_only,
            on_read: OnceLock::new(),
            has_on_read: AtomicBool::new(false),
            on_update: OnceLock::new(),
            has_on_update: AtomicBool::new(false),
            store_get,
            store_multi_get: None,
            store_multi_get_raw: None,
            store_find,
            store_seek: None,
            read_cache,
            hot_key_cache,
            prefetch_window: prefetch_enabled.then(|| RwLock::new(PrefetchWindow::new(window_cap))),
            prefetch_metrics: (prefetch_enabled || config.enable_read_cache)
                .then(|| Arc::new(PrefetchMetrics::new())),
            config,
            pattern_tracker: prefetch_enabled.then(|| RwLock::new(AccessPatternTracker::new())),
            access_seq: AtomicU64::new(0),
            commit_apply: None,
            commit_parent: None,
            isolated_fork: false,
            generation_source: None,
            observed_generation: AtomicU64::new(0),
            store_token: 0,
            access_observer: RwLock::new(None),
            has_access_observer: AtomicBool::new(false),
            dictionary_non_empty: Arc::new(AtomicBool::new(false)),
            bulk_raw_prefix_mask: Arc::new(AtomicU64::new(0)),
            singleton_raw_prefix_mask: Arc::new(AtomicU64::new(0)),
            pending_native_writes_mask: Arc::new(AtomicU32::new(0)),
        }
    }

    /// Installs the bounded store scan used by speculative prefetch.
    ///
    /// A cache without this delegate never prefetches: falling back to the
    /// unbounded `store_find` would reintroduce exactly the eager
    /// materialisation prefetch is supposed to avoid.
    pub fn set_store_seek<F>(&mut self, seek: F)
    where
        F: Fn(
                Option<&StorageKey>,
                Option<&StorageKey>,
                SeekDirection,
                usize,
            ) -> Vec<(StorageKey, StorageItem)>
            + Send
            + Sync
            + 'static,
    {
        self.store_seek = Some(Arc::new(seek));
    }

    /// Installs a batched lookup delegate used by `try_multi_get_uncached`.
    pub fn set_store_multi_get<F>(&mut self, multi_get: F)
    where
        F: Fn(&[StorageKey]) -> Vec<Option<StorageItem>> + Send + Sync + 'static,
    {
        self.store_multi_get = Some(Arc::new(multi_get));
    }

    /// Returns the prefetch counters as of this call.
    #[must_use]
    pub fn prefetch_metrics(&self) -> PrefetchMetricsSnapshot {
        self.prefetch_metrics
            .as_deref()
            .map_or_else(PrefetchMetricsSnapshot::default, PrefetchMetrics::snapshot)
    }

    pub(super) fn prefetch_window_capacity(&self) -> usize {
        prefetch_window_capacity(&self.config)
    }

    /// Binds this cache to a mutable backing store's version probe.
    ///
    /// Caches created over an immutable snapshot must not call this: a snapshot
    /// view never changes underneath its readers. Latest-state caches do change,
    /// so every read validates that no external commit happened since the
    /// previous one and drops mirrors and LRU entries when it did.
    pub fn set_generation_source<F>(&mut self, source: F)
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        let observed = source();
        self.generation_source = Some(Arc::new(source));
        self.observed_generation.store(observed, Ordering::Release);
    }

    /// Binds a snapshot-backed cache to the store generation active when the
    /// snapshot was opened so downstream caches distinguish sequential snapshots.
    pub fn set_snapshot_generation(&self, generation: u64) {
        self.observed_generation
            .store(generation, Ordering::Release);
    }

    #[inline]
    pub(super) fn native_contract_bit(contract_id: i32) -> Option<u32> {
        ((-32..=-1).contains(&contract_id)).then(|| 1u32 << ((-contract_id - 1) as u32))
    }

    #[inline]
    pub(super) fn mark_pending_contract_write(&self, contract_id: i32) {
        if let Some(bit) = Self::native_contract_bit(contract_id) {
            self.pending_native_writes_mask
                .fetch_or(bit, Ordering::Release);
        }
    }

    /// Returns the store generation counter currently seen by this cache.
    #[inline]
    pub fn store_generation(&self) -> u64 {
        if let Some(source) = &self.generation_source {
            source()
        } else if let Some(parent) = &self.commit_parent {
            parent.store_generation()
        } else {
            self.observed_generation.load(Ordering::Acquire)
        }
    }

    /// Returns true if any uncommitted write (`Added`, `Changed`, or `Deleted`)
    /// in this cache or its parent overlay belongs to `contract_id`.
    #[inline]
    pub fn has_pending_contract_writes(&self, contract_id: i32) -> bool {
        if let Some(parent) = &self.commit_parent
            && parent.has_pending_contract_writes(contract_id)
        {
            return true;
        }
        if let Some(bit) = Self::native_contract_bit(contract_id) {
            return (self.pending_native_writes_mask.load(Ordering::Acquire) & bit) != 0;
        }
        if !self.has_pending_changes() {
            return false;
        }
        self.state.read().dictionary.iter().any(|(key, trackable)| {
            key.id == contract_id
                && matches!(
                    trackable.state,
                    TrackState::Added | TrackState::Changed | TrackState::Deleted
                )
        })
    }

    /// Discards cached reads after the backing store changed outside this cache.
    ///
    /// Only `TrackState::None` mirrors are dropped: `Added`/`Changed`/`Deleted`
    /// entries are pending writes owned by this cache and must survive.
    #[inline]
    pub(super) fn refresh_if_store_changed(&self) {
        let Some(source) = &self.generation_source else {
            return;
        };
        let current = source();
        if current == self.observed_generation.load(Ordering::Acquire) {
            return;
        }

        {
            let mut state = self.state.write();
            let InnerState {
                dictionary,
                live_cells,
                ..
            } = &mut *state;
            dictionary.retain(|_, trackable| !matches!(trackable.state, TrackState::None));
            if !live_cells.is_empty() {
                live_cells.retain(|key, _| dictionary.contains_key(key));
            }
            if dictionary.is_empty() {
                self.dictionary_non_empty.store(false, Ordering::Release);
            }
        }
        if let Some(ref cache) = self.read_cache {
            cache.clear();
        }
        if let Some(ref cache) = self.hot_key_cache {
            cache.clear();
        }
        self.observed_generation.store(current, Ordering::Release);
        debug!(
            target: "neo",
            generation = current,
            "PersistenceDataCache dropped stale read state after an external commit"
        );
    }

    /// Returns true if PersistenceDataCache is read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns whether this cache has an authoritative persistent read view.
    ///
    /// A `None` result from [`Self::get`] is then a confirmed absence. Callers
    /// must retain a separate fallback only for detached caches without one.
    #[must_use]
    pub fn has_backing_store(&self) -> bool {
        self.store_get.is_some() || self.commit_parent.is_some()
    }

    /// Adds a handler for read events.
    pub fn on_read(&self, handler: OnEntryDelegate) {
        self.on_read
            .get_or_init(|| Arc::new(RwLock::new(Vec::new())))
            .write()
            .push(handler);
        self.has_on_read.store(true, Ordering::Release);
    }

    /// Adds a handler for update events.
    pub fn on_update(&self, handler: OnEntryDelegate) {
        self.on_update
            .get_or_init(|| Arc::new(RwLock::new(Vec::new())))
            .write()
            .push(handler);
        self.has_on_update.store(true, Ordering::Release);
    }

    /// Creates a cloned overlay cache that uses this cache as the backing store.
    pub fn clone_cache(&self) -> Self {
        self.clone_cache_with_parent(Arc::new(self.clone()))
    }

    /// Creates a cloned overlay cache sharing an existing `Arc<PersistenceDataCache>`
    /// parent without cloning the outer cache struct.
    #[must_use]
    pub fn clone_cache_from_arc(self: &Arc<Self>) -> Self {
        self.clone_cache_with_parent(Arc::clone(self))
    }

    fn clone_cache_with_parent(&self, parent: Arc<PersistenceDataCache>) -> Self {
        // Each overlay has an independent lifetime. A sibling may commit while this
        // overlay is still alive, so neither a private LRU nor TrackState::None read
        // mirrors may retain values with no opportunity for the parent to invalidate
        // them. Keep read caching in the shared parent; writes remain tracked locally.
        // Reads and drained commits delegate directly via `commit_parent` without
        // allocating closure wrappers or inactive hook/metrics structures.
        let observer = self.current_access_observer();
        let has_observer = observer.is_some();
        Self {
            state: Arc::new(RwLock::new(InnerState::new())),
            read_only: false,
            on_read: OnceLock::new(),
            has_on_read: AtomicBool::new(false),
            on_update: OnceLock::new(),
            has_on_update: AtomicBool::new(false),
            store_get: None,
            store_multi_get: None,
            store_multi_get_raw: None,
            store_find: None,
            store_seek: None,
            read_cache: None,
            hot_key_cache: None,
            config: DataCacheConfig {
                track_reads_in_write_cache: false,
                enable_read_cache: false,
                enable_hot_key_cache: false,
                prefetch: PrefetchConfig::disabled(),
                ..self.config
            },
            pattern_tracker: None,
            access_seq: AtomicU64::new(0),
            prefetch_window: None,
            prefetch_metrics: None,
            commit_apply: None,
            commit_parent: Some(parent),
            isolated_fork: false,
            generation_source: None,
            observed_generation: AtomicU64::new(0),
            store_token: self.store_token,
            access_observer: RwLock::new(observer),
            has_access_observer: AtomicBool::new(has_observer),
            dictionary_non_empty: Arc::new(AtomicBool::new(false)),
            bulk_raw_prefix_mask: Arc::new(AtomicU64::new(0)),
            singleton_raw_prefix_mask: Arc::new(AtomicU64::new(0)),
            pending_native_writes_mask: Arc::new(AtomicU32::new(0)),
        }
    }

    /// Merges tracked changes from another cache into this one.
    pub fn merge_tracked_items(&self, items: &[(StorageKey, Trackable)]) {
        self.merge_entries_batch(
            items
                .iter()
                .filter(|(_, trackable)| {
                    matches!(
                        trackable.state,
                        TrackState::Added | TrackState::Changed | TrackState::Deleted
                    )
                })
                .map(|(key, trackable)| (key.clone(), trackable.clone())),
            items.len(),
        );
    }

    /// Drains tracked changes and bulk raw writes from a child cache into this cache without cloning.
    pub fn merge_from_child(&self, child: &PersistenceDataCache) {
        let dict_non_empty = child.dictionary_non_empty.load(Ordering::Acquire);
        let raw_mask = child.bulk_raw_prefix_mask.load(Ordering::Acquire);
        let singleton_mask = child.singleton_raw_prefix_mask.load(Ordering::Acquire);
        if !dict_non_empty && raw_mask == 0 {
            return;
        }
        const INLINE_CAP: usize = 8;
        let mut inline_buf: [Option<(StorageKey, Trackable)>; INLINE_CAP] =
            std::array::from_fn(|_| None);
        let mut inline_len = 0usize;
        const INLINE_RAW_CAP: usize = 16;
        let mut inline_raw: [Option<(Vec<u8>, Vec<u8>)>; INLINE_RAW_CAP] =
            std::array::from_fn(|_| None);
        let mut inline_raw_len = 0usize;
        let (drained_heap, drained_raw): (Vec<(StorageKey, Trackable)>, Vec<(Vec<u8>, Vec<u8>)>) = {
            let mut child_state = child.state.write();
            child_state.live_cells.clear();
            child_state.state_root_dict_prefix_mask = 0;
            child.pending_native_writes_mask.store(0, Ordering::Release);
            child.dictionary_non_empty.store(false, Ordering::Release);
            child.bulk_raw_prefix_mask.store(0, Ordering::Release);
            child.singleton_raw_prefix_mask.store(0, Ordering::Release);
            let drained_dict = if child_state.dictionary.len() <= INLINE_CAP {
                for entry in child_state.dictionary.drain() {
                    inline_buf[inline_len] = Some(entry);
                    inline_len += 1;
                }
                Vec::new()
            } else {
                child_state.dictionary.drain().collect()
            };
            let drained_raw = if child_state.bulk_raw_writes.len() <= INLINE_RAW_CAP {
                for entry in child_state.bulk_raw_writes.drain(..) {
                    inline_raw[inline_raw_len] = Some(entry);
                    inline_raw_len += 1;
                }
                Vec::new()
            } else {
                std::mem::take(&mut child_state.bulk_raw_writes)
            };
            (drained_dict, drained_raw)
        };
        if inline_len > 0 {
            self.merge_entries_batch(
                inline_buf.into_iter().take(inline_len).flatten(),
                inline_len,
            );
        } else if !drained_heap.is_empty() {
            let len = drained_heap.len();
            self.merge_entries_batch(drained_heap, len);
        }
        if inline_raw_len > 0 {
            if self.can_stage_bulk_raw_writes() {
                self.merge_bulk_raw_entries(
                    inline_raw.into_iter().take(inline_raw_len).flatten(),
                    raw_mask,
                    singleton_mask,
                );
            } else {
                let wrapped: Vec<(StorageKey, StorageItem)> = inline_raw
                    .into_iter()
                    .take(inline_raw_len)
                    .flatten()
                    .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                    .collect();
                let _ = self.try_update_batch_uncached(wrapped);
            }
        } else if !drained_raw.is_empty() {
            if self.can_stage_bulk_raw_writes() {
                self.merge_bulk_raw_entries(drained_raw, raw_mask, singleton_mask);
            } else {
                let wrapped: Vec<(StorageKey, StorageItem)> = drained_raw
                    .into_iter()
                    .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                    .collect();
                let _ = self.try_update_batch_uncached(wrapped);
            }
        }
    }

    /// Creates an isolated writable fork backed by the same underlying store.
    ///
    /// The fork owns its write dictionary *and* its read cache. Sharing the
    /// parent's LRU would let speculative fork writes (and speculative reads
    /// that the parent can never invalidate) leak into the parent's view.
    pub fn fork_isolated(&self) -> Self {
        let state = self.state.read();
        let cloned_state = InnerState {
            dictionary: state.dictionary.clone(),
            live_cells: InnerState::new().live_cells,
            bulk_raw_writes: state.bulk_raw_writes.clone(),
            state_root_dict_prefix_mask: state.state_root_dict_prefix_mask,
        };
        let fork_non_empty = !cloned_state.dictionary.is_empty();
        let mut fork_raw_mask = 0u64;
        for (k, _) in &cloned_state.bulk_raw_writes {
            fork_raw_mask |= Self::raw_key_prefix_bit(k);
        }
        drop(state);

        let read_cache = self
            .config
            .enable_read_cache
            .then(|| Arc::new(ReadCache::new(self.config.read_cache_config)));
        // A fork owns a private hot-key cache: its speculative fills are
        // discarded together with the fork, never observed by the parent.
        let hot_key_cache = self.config.enable_hot_key_cache.then(|| {
            Arc::new(HotKeyCache::new(
                self.config.hot_key_cache_capacity,
                HOT_KEY_CACHE_SHARDS,
            ))
        });

        let on_read = OnceLock::new();
        if let Some(existing) = self.on_read.get() {
            let _ = on_read.set(Arc::clone(existing));
        }
        let on_update = OnceLock::new();
        if let Some(existing) = self.on_update.get() {
            let _ = on_update.set(Arc::clone(existing));
        }
        let observer = self.current_access_observer();
        let has_observer = observer.is_some();

        Self {
            state: Arc::new(RwLock::new(cloned_state)),
            read_only: self.read_only,
            on_read,
            has_on_read: AtomicBool::new(self.has_on_read.load(Ordering::Acquire)),
            on_update,
            has_on_update: AtomicBool::new(self.has_on_update.load(Ordering::Acquire)),
            store_get: self.store_get.as_ref().map(Arc::clone),
            store_multi_get: self.store_multi_get.as_ref().map(Arc::clone),
            store_multi_get_raw: self.store_multi_get_raw.as_ref().map(Arc::clone),
            store_find: self.store_find.as_ref().map(Arc::clone),
            store_seek: self.store_seek.as_ref().map(Arc::clone),
            read_cache,
            hot_key_cache,
            // A fork owns a private, short-lived read cache: speculative fills
            // would be discarded with it, so prefetch stays off in forks.
            config: DataCacheConfig {
                prefetch: PrefetchConfig::disabled(),
                ..self.config
            },
            pattern_tracker: None,
            access_seq: AtomicU64::new(0),
            prefetch_window: None,
            prefetch_metrics: self.prefetch_metrics.as_ref().map(Arc::clone),
            commit_apply: None,
            commit_parent: self.commit_parent.as_ref().map(Arc::clone),
            isolated_fork: true,
            generation_source: self.generation_source.as_ref().map(Arc::clone),
            observed_generation: AtomicU64::new(self.observed_generation.load(Ordering::Acquire)),
            store_token: self.store_token,
            access_observer: RwLock::new(observer),
            has_access_observer: AtomicBool::new(has_observer),
            dictionary_non_empty: Arc::new(AtomicBool::new(fork_non_empty)),
            bulk_raw_prefix_mask: Arc::new(AtomicU64::new(fork_raw_mask)),
            singleton_raw_prefix_mask: Arc::new(AtomicU64::new(
                self.singleton_raw_prefix_mask.load(Ordering::Acquire),
            )),
            pending_native_writes_mask: Arc::new(AtomicU32::new(
                self.pending_native_writes_mask.load(Ordering::Acquire),
            )),
        }
    }
}
