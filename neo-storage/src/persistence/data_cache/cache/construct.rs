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
        config: DataCacheConfig,
    ) -> Self {
        let has_store = store_get.is_some();
        let hot_key_cache = (has_store && config.enable_hot_key_cache).then(|| {
            Arc::new(HotKeyCache::new(
                config.hot_key_cache_capacity,
                HOT_KEY_CACHE_SHARDS,
            ))
        });

        let backing = (store_get.is_some() || store_find.is_some()).then(|| {
            StoreBacking::Callbacks(Arc::new(CallbackBacking {
                store_get,
                store_find,
                ..CallbackBacking::default()
            }))
        });

        Self {
            shared: Arc::new(SharedCacheState::new(0)),
            read_only,
            on_read: OnceLock::new(),
            has_on_read: AtomicBool::new(false),
            on_update: OnceLock::new(),
            has_on_update: AtomicBool::new(false),
            backing,
            hot_key_cache,
            config,
            commit_apply: None,
            commit_parent: None,
            isolated_fork: false,
            generation_source: None,
            store_token: 0,
            access_observer: RwLock::new(None),
            has_access_observer: AtomicBool::new(false),
            state_reads_collector: RwLock::new(None),
            has_state_reads_collector: AtomicBool::new(false),
            benefits_from_prewarm: false,
        }
    }

    /// Creates a new `PersistenceDataCache` directly backed by a single shared
    /// [`Store`] or [`StoreSnapshot`] handle without allocating six wrapper closures.
    pub(crate) fn new_with_backing(
        read_only: bool,
        backing: StoreBacking,
        config: DataCacheConfig,
    ) -> Self {
        Self::new_with_backing_and_hot_key_cache(read_only, backing, config, None)
    }

    /// Creates a new `PersistenceDataCache` reusing a caller-owned
    /// generation-scoped [`HotKeyCache`] instead of allocating fresh shards.
    pub(crate) fn new_with_backing_and_hot_key_cache(
        read_only: bool,
        backing: StoreBacking,
        config: DataCacheConfig,
        shared_hot_key_cache: Option<Arc<HotKeyCache>>,
    ) -> Self {
        let (observed_generation, store_token, benefits_from_prewarm) = match &backing {
            StoreBacking::Store(store) => (store.state_generation(), store.store_token(), false),
            StoreBacking::Snapshot(snapshot) => (
                snapshot.state_generation(),
                snapshot.store_token(),
                snapshot.benefits_from_prewarm(),
            ),
            StoreBacking::Callbacks(_) => (0, 0, false),
        };
        let hot_key_cache = match shared_hot_key_cache {
            Some(shared) => {
                shared.ensure_generation(observed_generation);
                Some(shared)
            }
            None => config.enable_hot_key_cache.then(|| {
                let cache = Arc::new(HotKeyCache::new(
                    config.hot_key_cache_capacity,
                    HOT_KEY_CACHE_SHARDS,
                ));
                cache.ensure_generation(observed_generation);
                cache
            }),
        };
        Self {
            shared: Arc::new(SharedCacheState::new(observed_generation)),
            read_only,
            on_read: OnceLock::new(),
            has_on_read: AtomicBool::new(false),
            on_update: OnceLock::new(),
            has_on_update: AtomicBool::new(false),
            backing: Some(backing),
            hot_key_cache,
            config,
            commit_apply: None,
            commit_parent: None,
            isolated_fork: false,
            generation_source: None,
            store_token,
            access_observer: RwLock::new(None),
            has_access_observer: AtomicBool::new(false),
            state_reads_collector: RwLock::new(None),
            has_state_reads_collector: AtomicBool::new(false),
            benefits_from_prewarm,
        }
    }

    #[inline]
    pub(crate) fn backing_snapshot(&self) -> Option<&Arc<dyn StoreSnapshot>> {
        match &self.backing {
            Some(StoreBacking::Snapshot(snapshot)) => Some(snapshot),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn backing_store(&self) -> Option<&Arc<dyn Store>> {
        match &self.backing {
            Some(StoreBacking::Store(store)) => Some(store),
            _ => None,
        }
    }

    /// Returns a process-unique `(store_id, version)` identity when this cache
    /// has zero uncommitted local or parent mutations and fronts an immutable
    /// pinned [`StoreSnapshot`].
    ///
    /// Live mutable [`StoreBacking::Store`] views intentionally return `None`
    /// because concurrent commits could race between reading the view ID and
    /// loading cached entries.
    #[inline]
    pub fn immutable_backing_view(&self) -> Option<(usize, u64)> {
        if self.commit_parent.is_some()
            || self
                .shared
                .singleton_raw_prefix_mask
                .load(Ordering::Acquire)
                != 0
            || self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) != 0
            || self.shared.dictionary_non_empty.load(Ordering::Acquire)
        {
            return None;
        }
        match &self.backing {
            Some(StoreBacking::Snapshot(snapshot)) => snapshot.pinned_rpc_view(),
            _ => None,
        }
    }

    /// Ensures the backing snapshot holds a reusable read transaction before a
    /// sequence of reads.
    pub fn try_prepare_read(&self) -> crate::StorageResult<()> {
        if let Some(StoreBacking::Snapshot(snapshot)) = &self.backing {
            snapshot.try_prepare_read()?;
        }
        Ok(())
    }

    /// Creates an independent read-only root for work that can outlive this cache.
    /// Only a clean pinned snapshot without overlays, hooks or read observers
    /// can be detached. The returned cache shares the snapshot's original pin.
    ///
    /// Keep the detached cache alive until the worker finishes. Dropping the
    /// source is safe, but no holder may manually release the shared read pin
    /// (including age-based release) while the worker can still read it.
    #[must_use]
    pub fn detached_pinned_read(&self) -> Option<Self> {
        self.immutable_backing_view()?;
        if self.isolated_fork
            || self.commit_apply.is_some()
            || self.generation_source.is_some()
            || self.on_read.get().is_some()
            || self.on_update.get().is_some()
            || self.is_observing_reads()
            || self.shared.overlay_mirrors_mask.load(Ordering::Acquire) != 0
        {
            return None;
        }

        // A snapshot's state_generation() can already report the next commit.
        // Keep the original cache's metadata without querying the live store.
        let mut reader = Self::with_config(
            true,
            DataCacheConfig {
                track_reads_in_write_cache: false,
                enable_hot_key_cache: false,
                ..self.config
            },
        );
        reader.backing = Some(StoreBacking::Snapshot(Arc::clone(self.backing_snapshot()?)));
        reader.set_snapshot_generation(self.store_generation());
        reader.store_token = self.store_token;
        reader.benefits_from_prewarm = self.benefits_from_prewarm;
        Some(reader)
    }

    pub(super) fn callbacks_mut(&mut self) -> &mut CallbackBacking {
        if !matches!(self.backing, Some(StoreBacking::Callbacks(_))) {
            self.backing = Some(StoreBacking::Callbacks(
                Arc::new(CallbackBacking::default()),
            ));
        }
        match self.backing.as_mut() {
            Some(StoreBacking::Callbacks(cb)) => Arc::make_mut(cb),
            _ => unreachable!("Callbacks backing was just installed"),
        }
    }

    #[inline]
    pub(super) fn has_backing_get(&self) -> bool {
        match &self.backing {
            Some(StoreBacking::Store(_) | StoreBacking::Snapshot(_)) => true,
            Some(StoreBacking::Callbacks(cb)) => cb.store_get.is_some(),
            None => false,
        }
    }

    #[inline]
    pub(super) fn has_backing_find(&self) -> bool {
        match &self.backing {
            Some(StoreBacking::Store(_) | StoreBacking::Snapshot(_)) => true,
            Some(StoreBacking::Callbacks(cb)) => cb.store_find.is_some(),
            None => false,
        }
    }

    #[inline]
    pub(super) fn has_backing_seek(&self) -> bool {
        match &self.backing {
            Some(StoreBacking::Store(_) | StoreBacking::Snapshot(_)) => true,
            Some(StoreBacking::Callbacks(cb)) => cb.store_seek.is_some(),
            None => false,
        }
    }

    #[inline]
    pub(super) fn has_backing_multi_get_raw(&self) -> bool {
        match &self.backing {
            Some(StoreBacking::Snapshot(_)) => true,
            Some(StoreBacking::Callbacks(cb)) => cb.store_multi_get_raw.is_some(),
            Some(StoreBacking::Store(_)) | None => false,
        }
    }

    #[inline]
    pub(super) fn backing_get(&self, key: &StorageKey) -> Option<StorageItem> {
        match &self.backing {
            Some(StoreBacking::Store(store)) => store.try_get(key),
            Some(StoreBacking::Snapshot(snapshot)) => key.with_serialized_bytes(|key_bytes| {
                let mut item = None;
                snapshot.with_raw_value_bytes(key_bytes, &mut |bytes| {
                    item = Some(StorageItem::from_slice(bytes));
                });
                item
            }),
            Some(StoreBacking::Callbacks(cb)) => {
                cb.store_get.as_ref().and_then(|getter| getter(key))
            }
            None => None,
        }
    }

    pub(super) fn backing_multi_get(
        &self,
        keys: &[StorageKey],
    ) -> Option<Vec<Option<StorageItem>>> {
        match &self.backing {
            Some(StoreBacking::Store(store)) => Some(store.try_multi_get(keys)),
            Some(StoreBacking::Snapshot(snapshot)) => {
                let mut arena = Vec::with_capacity(keys.len() * 36);
                let mut ranges = Vec::with_capacity(keys.len());
                for key in keys {
                    let start = arena.len();
                    key.with_serialized_bytes(|raw| arena.extend_from_slice(raw));
                    ranges.push((start, arena.len()));
                }
                let key_slices: Vec<&[u8]> = ranges
                    .into_iter()
                    .map(|(start, end)| &arena[start..end])
                    .collect();
                Some(
                    snapshot
                        .try_multi_get_bytes(&key_slices)
                        .into_iter()
                        .map(|opt| opt.map(StorageItem::from_bytes))
                        .collect(),
                )
            }
            Some(StoreBacking::Callbacks(cb)) => {
                if let Some(store_multi_get) = &cb.store_multi_get {
                    Some(store_multi_get(keys))
                } else {
                    cb.store_get
                        .as_ref()
                        .map(|getter| keys.iter().map(|key| getter(key)).collect())
                }
            }
            None => None,
        }
    }

    pub(super) fn backing_multi_get_raw(&self, raw_keys: &[&[u8]]) -> Option<Vec<Option<Vec<u8>>>> {
        match &self.backing {
            Some(StoreBacking::Snapshot(snapshot)) => Some(snapshot.try_multi_get_bytes(raw_keys)),
            Some(StoreBacking::Callbacks(cb)) => {
                cb.store_multi_get_raw.as_ref().map(|g| g(raw_keys))
            }
            Some(StoreBacking::Store(_)) | None => None,
        }
    }

    pub(super) fn backing_find(
        &self,
        prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Option<Vec<(StorageKey, StorageItem)>> {
        match &self.backing {
            Some(StoreBacking::Store(store)) => Some(store.find(prefix, direction).collect()),
            Some(StoreBacking::Snapshot(snapshot)) => {
                let prefix_bytes = prefix.map(|key| key.as_bytes().into_owned());
                Some(
                    snapshot
                        .find(prefix_bytes.as_ref(), direction)
                        .map(|(key, value)| {
                            (StorageKey::from_bytes(&key), StorageItem::from_bytes(value))
                        })
                        .collect(),
                )
            }
            Some(StoreBacking::Callbacks(cb)) => {
                cb.store_find.as_ref().map(|find| find(prefix, direction))
            }
            None => None,
        }
    }

    pub(super) fn backing_seek(
        &self,
        prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Option<Vec<(StorageKey, StorageItem)>> {
        match &self.backing {
            Some(StoreBacking::Store(store)) => {
                Some(store.seek_limited(prefix, start, direction, limit))
            }
            Some(StoreBacking::Snapshot(snapshot)) => {
                if let Some(rows) =
                    snapshot.seek_limited_storage_keys(prefix, start, direction, limit)
                {
                    return Some(rows);
                }
                let run = |p: Option<&[u8]>, s: Option<&[u8]>| {
                    snapshot
                        .seek_limited_bytes(p, s, direction, limit)
                        .into_iter()
                        .map(|(key, value)| {
                            (StorageKey::from_bytes(&key), StorageItem::from_bytes(value))
                        })
                        .collect()
                };
                let rows = match (prefix, start) {
                    (Some(pk), Some(sk)) => pk.with_serialized_bytes(|pb| {
                        sk.with_serialized_bytes(|sb| run(Some(pb), Some(sb)))
                    }),
                    (Some(pk), None) => pk.with_serialized_bytes(|pb| run(Some(pb), None)),
                    (None, Some(sk)) => sk.with_serialized_bytes(|sb| run(None, Some(sb))),
                    (None, None) => run(None, None),
                };
                Some(rows)
            }
            Some(StoreBacking::Callbacks(cb)) => cb
                .store_seek
                .as_ref()
                .map(|seek| seek(prefix, start, direction, limit)),
            None => None,
        }
    }

    /// Configures whether batched pre-execution `multi_get` warming benefits this cache.
    #[inline]
    pub fn set_benefits_from_prewarm(&mut self, value: bool) {
        self.benefits_from_prewarm = value;
    }

    /// Returns `true` when batched pre-execution `multi_get` warming is beneficial.
    #[inline]
    #[must_use]
    pub fn benefits_from_prewarm(&self) -> bool {
        self.benefits_from_prewarm
    }

    /// Lock-free check for whether a storage access observer is currently attached.
    #[inline]
    #[must_use]
    pub fn has_access_observer(&self) -> bool {
        self.has_access_observer.load(Ordering::Acquire)
    }

    /// Lock-free check for whether a block `state_reads` collector is currently attached.
    #[inline]
    #[must_use]
    pub fn has_state_reads_collector(&self) -> bool {
        !self.isolated_fork && self.has_state_reads_collector.load(Ordering::Acquire)
    }

    /// Lock-free check for whether either a Block-STM access observer or a block
    /// `state_reads` collector is observing storage reads on this cache.
    #[inline]
    #[must_use]
    pub fn is_observing_reads(&self) -> bool {
        self.has_access_observer() || self.has_state_reads_collector()
    }

    /// Installs a bounded store seek delegate.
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
        self.callbacks_mut().store_seek = Some(Arc::new(seek));
    }

    /// Installs a zero-copy raw-byte reader used by [`Self::with_value_bytes`].
    pub fn set_store_with_raw<F>(&mut self, with_raw: F)
    where
        F: Fn(&[u8], &mut dyn FnMut(&[u8])) -> bool + Send + Sync + 'static,
    {
        self.callbacks_mut().store_with_raw = Some(Arc::new(with_raw));
    }

    /// Installs a batched lookup delegate used by `try_multi_get_uncached`.
    pub fn set_store_multi_get<F>(&mut self, multi_get: F)
    where
        F: Fn(&[StorageKey]) -> Vec<Option<StorageItem>> + Send + Sync + 'static,
    {
        self.callbacks_mut().store_multi_get = Some(Arc::new(multi_get));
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
        if let Some(hot) = &self.hot_key_cache {
            hot.ensure_generation(observed);
        }
        self.shared
            .observed_generation
            .store(observed, Ordering::Release);
    }

    /// Binds a snapshot-backed cache to the store generation active when the
    /// snapshot was opened so downstream caches distinguish sequential snapshots.
    pub fn set_snapshot_generation(&self, generation: u64) {
        if let Some(hot) = &self.hot_key_cache {
            hot.ensure_generation(generation);
        }
        self.shared
            .observed_generation
            .store(generation, Ordering::Release);
    }

    #[inline]
    pub(super) fn native_contract_bit(contract_id: i32) -> Option<u32> {
        ((-32..=-1).contains(&contract_id)).then(|| 1u32 << ((-contract_id - 1) as u32))
    }

    /// Native lookups retain their lock-free bits. StateRoot has its own bit.
    /// Other contracts share a slow path that checks the dictionary by ID.
    #[inline]
    pub(super) fn overlay_mirror_bit(contract_id: i32) -> u64 {
        if contract_id == i32::MIN {
            return 1 << 32;
        }
        Self::native_contract_bit(contract_id).map_or(1 << 33, u64::from)
    }

    /// Returns the bitmask slot assigned to a native contract id (`-32..=-1`), or `0`.
    #[inline]
    #[must_use]
    pub const fn native_contract_mask_bit(contract_id: i32) -> u32 {
        if contract_id >= -32 && contract_id <= -1 {
            1u32 << ((-contract_id - 1) as u32)
        } else {
            0
        }
    }

    /// Returns the native-contract write bitmask staged directly in this cache
    /// overlay (excluding any `commit_parent` writes).
    #[inline]
    #[must_use]
    pub fn own_pending_native_writes_mask(&self) -> u32 {
        self.shared
            .pending_native_writes_mask
            .load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn mark_pending_contract_write(&self, contract_id: i32) {
        if let Some(bit) = Self::native_contract_bit(contract_id) {
            self.shared
                .pending_native_writes_mask
                .fetch_or(bit, Ordering::Release);
        }
    }

    /// Returns the store generation counter currently seen by this cache.
    #[inline]
    pub fn store_generation(&self) -> u64 {
        if let Some(StoreBacking::Store(store)) = &self.backing {
            store.state_generation()
        } else if let Some(source) = &self.generation_source {
            source()
        } else if let Some(parent) = &self.commit_parent {
            parent.store_generation()
        } else {
            self.shared.observed_generation.load(Ordering::Acquire)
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
            return (self
                .shared
                .pending_native_writes_mask
                .load(Ordering::Acquire)
                & bit)
                != 0;
        }
        if contract_id != i32::MIN && !self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            return false;
        }
        let state = self.shared.inner.read();
        if contract_id == i32::MIN
            && state
                .raw_state_rows(None)
                .is_some_and(|mut rows| rows.next().is_some())
        {
            return true;
        }
        state.dictionary.iter().any(|(key, trackable)| {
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
    pub(super) fn refresh_if_store_changed(&self) -> u64 {
        let observed = self.shared.observed_generation.load(Ordering::Acquire);
        let current = if let Some(StoreBacking::Store(store)) = &self.backing {
            store.state_generation()
        } else if let Some(source) = &self.generation_source {
            source()
        } else {
            return observed;
        };
        if current <= observed {
            return observed;
        }

        if let Some(ref cache) = self.hot_key_cache {
            cache.ensure_generation(current);
        }
        {
            let mut state = self.shared.inner.write();
            // A faster reader may have refreshed all clones while we waited.
            let observed = self.shared.observed_generation.load(Ordering::Relaxed);
            if current <= observed {
                return observed;
            }
            let InnerState {
                dictionary,
                live_cells,
                ..
            } = &mut *state;
            dictionary.retain(|_, trackable| {
                !matches!(trackable.state, TrackState::None | TrackState::NotFound)
            });
            self.shared.overlay_mirrors_mask.store(0, Ordering::Release);
            if !live_cells.is_empty() {
                live_cells.retain(|key, _| dictionary.contains_key(key));
            }
            if dictionary.is_empty() {
                self.shared
                    .dictionary_non_empty
                    .store(false, Ordering::Release);
            }
            // Publish under the dictionary lock so late reads from an older
            // generation cannot install mirrors after this invalidation.
            self.shared
                .observed_generation
                .store(current, Ordering::Release);
        }
        debug!(
            target: "neo",
            generation = current,
            "PersistenceDataCache dropped stale read state after an external commit"
        );
        current
    }

    /// Returns true if PersistenceDataCache is read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns `(store_token, mvcc_epoch)` when this cache reads through a
    /// pinned, unmodified MVCC snapshot backing store.
    #[inline]
    #[must_use]
    pub fn mvcc_epoch(&self) -> Option<(usize, u64)> {
        if self.has_pending_changes()
            || self.shared.overlay_mirrors_mask.load(Ordering::Acquire) != 0
        {
            return None;
        }
        if let Some(StoreBacking::Snapshot(snapshot)) = &self.backing {
            return snapshot
                .mvcc_epoch()
                .filter(|_| self.store_token != 0)
                .map(|epoch| (self.store_token, epoch));
        }
        if self.backing.is_none()
            && let Some(ref parent) = self.commit_parent
        {
            return parent.mvcc_epoch();
        }
        None
    }

    /// Returns `(store_token, mvcc_epoch)` when this cache and its parent chain
    /// contain no pending writes or retained overlay values for `contract_id`.
    ///
    /// Unlike [`Self::mvcc_epoch`], unrelated writes (such as `LedgerContract`
    /// persisting block headers at `contract_id == -4`) do not invalidate the
    /// returned epoch.
    #[inline]
    #[must_use]
    pub fn mvcc_epoch_for_contract(&self, contract_id: i32) -> Option<(usize, u64)> {
        let snapshot = self.clean_snapshot_for_contract(contract_id)?;
        let token = snapshot.store_token();
        (token != 0).then_some((token, snapshot.mvcc_epoch()?))
    }

    /// Identifies the exact pinned view, including in-memory snapshots, while
    /// no overlay has modified this contract. Live readers have no stable view.
    #[must_use]
    pub fn pinned_view_for_contract(&self, contract_id: i32) -> Option<(usize, u64)> {
        self.clean_snapshot_for_contract(contract_id)?
            .pinned_rpc_view()
    }

    pub(super) fn clean_snapshot_for_contract(
        &self,
        contract_id: i32,
    ) -> Option<&dyn StoreSnapshot> {
        if self.has_pending_contract_writes(contract_id) {
            return None;
        }
        let bit = Self::overlay_mirror_bit(contract_id);
        let mut cache = self;
        loop {
            if cache.shared.overlay_mirrors_mask.load(Ordering::Acquire) & bit != 0
                && (contract_id == i32::MIN
                    || Self::native_contract_bit(contract_id).is_some()
                    || cache
                        .shared
                        .inner
                        .read()
                        .dictionary
                        .keys()
                        .any(|key| key.id == contract_id))
            {
                return None;
            }
            match &cache.backing {
                Some(StoreBacking::Snapshot(snapshot)) => return Some(snapshot.as_ref()),
                None => cache = cache.commit_parent.as_deref()?,
                _ => return None,
            }
        }
    }

    /// Returns `(store_token, mvcc_epoch)` when this cache and its parent chain
    /// contain no pending writes or retained overlay values for `ContractManagement`.
    ///
    /// Unlike [`Self::mvcc_epoch`], unrelated writes (such as `LedgerContract`
    /// persisting block headers at `contract_id == -4`) do not invalidate the
    /// contract metadata epoch.
    #[inline]
    #[must_use]
    pub fn contract_metadata_epoch(&self) -> Option<(usize, u64)> {
        self.mvcc_epoch_for_contract(-1)
    }

    /// Identifies a pinned memory view for the contract metadata cache only.
    /// A child can inherit the view while its ContractManagement data matches the pin.
    pub fn memory_contract_metadata_id(&self) -> Option<usize> {
        self.clean_snapshot_for_contract(-1)?
            .memory_contract_metadata_id()
    }

    /// Returns whether this cache has an authoritative persistent read view.
    ///
    /// A `None` result from [`Self::get`] is then a confirmed absence. Callers
    /// must retain a separate fallback only for detached caches without one.
    #[must_use]
    pub fn has_backing_store(&self) -> bool {
        self.has_backing_get() || self.commit_parent.is_some()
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

    /// Resets a recycled overlay cache (produced by [`Self::detach_child_for_reuse`])
    /// so it acts as a fresh empty child overlay over `parent` while retaining
    /// its backing hash-table and arena allocations.
    ///
    /// Returns `false` without mutating `self` if `self.shared` is still aliased.
    pub fn reset_child_for_reuse(&mut self, parent: Arc<PersistenceDataCache>) -> bool {
        let Some(shared) = Arc::get_mut(&mut self.shared) else {
            return false;
        };
        shared.clear_dictionary_flags();
        shared.bulk_raw_prefix_mask.store(0, Ordering::Release);
        shared.singleton_raw_prefix_mask.store(0, Ordering::Release);
        let state = shared.inner.get_mut();
        state.dictionary.clear();
        state.live_cells.clear();
        state.bulk_raw_writes.clear();
        state.owned_raw_writes.clear();
        state.singleton_raw_writes.clear();
        state.raw_write_index.get_mut().clear();
        state.state_root_dict_prefix_mask = 0;

        let observer = parent.current_access_observer();
        let has_observer = observer.is_some();
        self.read_only = false;
        self.config = DataCacheConfig {
            track_reads_in_write_cache: false,
            enable_hot_key_cache: false,
            ..parent.config
        };
        let collector = parent.current_state_reads_collector();
        self.commit_parent = Some(parent);
        self.isolated_fork = false;
        self.store_token = self.commit_parent.as_ref().map_or(0, |p| p.store_token);
        self.benefits_from_prewarm = self
            .commit_parent
            .as_ref()
            .is_some_and(|p| p.benefits_from_prewarm);
        *self.access_observer.get_mut() = observer;
        self.has_access_observer
            .store(has_observer, Ordering::Release);
        let has_collector = collector.is_some();
        *self.state_reads_collector.get_mut() = collector;
        self.has_state_reads_collector
            .store(has_collector, Ordering::Release);
        true
    }

    /// Clears any uncommitted child writes, drops `commit_parent`, and detaches
    /// any access observer so the overlay can sit idle in a pool without
    /// pinning the parent snapshot or leaking uncommitted state.
    pub fn detach_child_for_reuse(&mut self) -> bool {
        if self.has_on_read.load(Ordering::Acquire)
            || self.has_on_update.load(Ordering::Acquire)
            || self.isolated_fork
            || self.hot_key_cache.is_some()
            || self.backing.is_some()
            || self.commit_apply.is_some()
            || self.generation_source.is_some()
        {
            return false;
        }
        let Some(shared) = Arc::get_mut(&mut self.shared) else {
            return false;
        };
        if shared.dictionary_non_empty.load(Ordering::Relaxed)
            || shared.bulk_raw_prefix_mask.load(Ordering::Relaxed) != 0
            || shared.singleton_raw_prefix_mask.load(Ordering::Relaxed) != 0
            || shared.pending_native_writes_mask.load(Ordering::Relaxed) != 0
        {
            let state = shared.inner.get_mut();
            state.dictionary.clear();
            state.live_cells.clear();
            state.bulk_raw_writes.clear();
            state.owned_raw_writes.clear();
            state.singleton_raw_writes.clear();
            state.raw_write_index.get_mut().clear();
            state.state_root_dict_prefix_mask = 0;
            shared.clear_dictionary_flags();
            shared.bulk_raw_prefix_mask.store(0, Ordering::Release);
            shared.singleton_raw_prefix_mask.store(0, Ordering::Release);
        }
        self.commit_parent = None;
        *self.access_observer.get_mut() = None;
        self.has_access_observer.store(false, Ordering::Release);
        *self.state_reads_collector.get_mut() = None;
        self.has_state_reads_collector
            .store(false, Ordering::Release);
        true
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
        let collector = if self.isolated_fork {
            None
        } else {
            self.current_state_reads_collector()
        };
        let has_collector = collector.is_some();
        Self {
            shared: Arc::new(SharedCacheState::new(0)),
            read_only: false,
            on_read: OnceLock::new(),
            has_on_read: AtomicBool::new(false),
            on_update: OnceLock::new(),
            has_on_update: AtomicBool::new(false),
            backing: None,
            hot_key_cache: None,
            config: DataCacheConfig {
                track_reads_in_write_cache: false,
                enable_hot_key_cache: false,
                ..self.config
            },
            commit_apply: None,
            commit_parent: Some(parent),
            isolated_fork: false,
            generation_source: None,
            store_token: self.store_token,
            access_observer: RwLock::new(observer),
            has_access_observer: AtomicBool::new(has_observer),
            state_reads_collector: RwLock::new(collector),
            has_state_reads_collector: AtomicBool::new(has_collector),
            benefits_from_prewarm: self.benefits_from_prewarm,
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
        if Arc::ptr_eq(&self.shared, &child.shared) {
            return;
        }
        self.refresh_if_store_changed();
        // Load raw masks before dictionary_non_empty (reversing commit_writable's Release order).
        let singleton_mask = child
            .shared
            .singleton_raw_prefix_mask
            .load(Ordering::Acquire);
        let raw_mask = child.shared.bulk_raw_prefix_mask.load(Ordering::Acquire);
        let dict_non_empty = child.shared.dictionary_non_empty.load(Ordering::Acquire);
        if !dict_non_empty && raw_mask == 0 && singleton_mask == 0 {
            return;
        }
        let can_fast_merge = !self.read_only
            && !self.has_on_update.load(Ordering::Acquire)
            && ((raw_mask == 0 && singleton_mask == 0) || self.can_stage_bulk_raw_writes());
        if can_fast_merge {
            // Fast path: merge directly from `child` into `self` while preserving
            // `child`'s backing Vec/RawWriteArena capacities across block reuse.
            let mut deferred_deletes: Vec<StorageKey> = Vec::new();
            let mut deferred_raw: Option<(
                u64,
                u64,
                RawWriteArena,
                Vec<(Vec<u8>, Vec<u8>)>,
                Vec<(Vec<u8>, Vec<u8>)>,
            )> = None;
            let mut fall_back_slow = false;
            {
                let mut state = self.shared.inner.write();
                let mut child_state = child.shared.inner.write();
                let raw_present = !child_state.bulk_raw_writes.is_empty()
                    || !child_state.owned_raw_writes.is_empty();
                let singleton_present = !child_state.singleton_raw_writes.is_empty();
                if (raw_present || singleton_present) && !self.can_stage_bulk_raw_writes() {
                    fall_back_slow = true;
                } else {
                    let actual_raw_mask = child.shared.bulk_raw_prefix_mask.load(Ordering::Acquire);
                    let actual_singleton_mask = child
                        .shared
                        .singleton_raw_prefix_mask
                        .load(Ordering::Acquire);
                    if !child_state.dictionary.is_empty() {
                        let len = child_state.dictionary.len();
                        self.merge_entries_into_locked_state(
                            &mut state,
                            child_state.dictionary.drain(),
                            len,
                            &mut deferred_deletes,
                        );
                    }
                    if !deferred_deletes.is_empty() && (raw_present || singleton_present) {
                        let bulk = if !child_state.bulk_raw_writes.is_empty() {
                            std::mem::take(&mut child_state.bulk_raw_writes)
                        } else {
                            RawWriteArena::default()
                        };
                        let owned = if !child_state.owned_raw_writes.is_empty() {
                            std::mem::take(&mut child_state.owned_raw_writes)
                        } else {
                            Vec::new()
                        };
                        let singletons = if !child_state.singleton_raw_writes.is_empty() {
                            std::mem::take(&mut child_state.singleton_raw_writes)
                        } else {
                            Vec::new()
                        };
                        deferred_raw = Some((
                            actual_raw_mask,
                            actual_singleton_mask,
                            bulk,
                            owned,
                            singletons,
                        ));
                    } else {
                        if raw_present {
                            if !child_state.bulk_raw_writes.is_empty() {
                                self.demote_higher_tiers_to_bulk(&mut state);
                                state
                                    .bulk_raw_writes
                                    .append_arena(&child_state.bulk_raw_writes);
                                child_state.bulk_raw_writes.clear();
                            }
                            if !child_state.owned_raw_writes.is_empty() {
                                self.demote_singletons_to_owned(&mut state);
                                state
                                    .owned_raw_writes
                                    .append(&mut child_state.owned_raw_writes);
                            }
                            state.raw_write_index.get_mut().clear();
                            self.shared
                                .bulk_raw_prefix_mask
                                .fetch_or(actual_raw_mask, Ordering::Release);
                        }
                        if singleton_present {
                            for (k, v) in child_state.singleton_raw_writes.drain(..) {
                                if let Some((_, existing_val)) = state
                                    .singleton_raw_writes
                                    .iter_mut()
                                    .find(|(candidate, _)| candidate.as_slice() == k.as_slice())
                                {
                                    *existing_val = v;
                                } else {
                                    state.singleton_raw_writes.push((k, v));
                                }
                            }
                            self.shared
                                .singleton_raw_prefix_mask
                                .fetch_or(actual_singleton_mask, Ordering::Release);
                        }
                    }
                    // Clear child visibility only after parent state & masks are published.
                    child_state.live_cells.clear();
                    child_state.state_root_dict_prefix_mask = 0;
                    child_state.raw_write_index.get_mut().clear();
                    child.shared.clear_dictionary_flags();
                    child
                        .shared
                        .bulk_raw_prefix_mask
                        .store(0, Ordering::Release);
                    child
                        .shared
                        .singleton_raw_prefix_mask
                        .store(0, Ordering::Release);
                }
            }
            if !fall_back_slow {
                for key in deferred_deletes {
                    self.apply_delete(&key);
                }
                if let Some((actual_raw_mask, actual_singleton_mask, bulk, mut owned, singletons)) =
                    deferred_raw
                {
                    let mut state = self.shared.inner.write();
                    if !bulk.is_empty() || !owned.is_empty() {
                        if !bulk.is_empty() {
                            self.demote_higher_tiers_to_bulk(&mut state);
                            state.bulk_raw_writes.append_arena(&bulk);
                        }
                        if !owned.is_empty() {
                            self.demote_singletons_to_owned(&mut state);
                            state.owned_raw_writes.append(&mut owned);
                        }
                        state.raw_write_index.get_mut().clear();
                        self.shared
                            .bulk_raw_prefix_mask
                            .fetch_or(actual_raw_mask, Ordering::Release);
                    }
                    if !singletons.is_empty() {
                        for (k, v) in singletons {
                            if let Some((_, existing_val)) = state
                                .singleton_raw_writes
                                .iter_mut()
                                .find(|(candidate, _)| candidate.as_slice() == k.as_slice())
                            {
                                *existing_val = v;
                            } else {
                                state.singleton_raw_writes.push((k, v));
                            }
                        }
                        self.shared
                            .singleton_raw_prefix_mask
                            .fetch_or(actual_singleton_mask, Ordering::Release);
                    }
                }
                return;
            }
        }

        const INLINE_CAP: usize = 8;
        let mut inline_buf: [Option<(StorageKey, Trackable)>; INLINE_CAP] =
            [None, None, None, None, None, None, None, None];
        let mut inline_len = 0usize;
        let (
            actual_raw_mask,
            actual_singleton_mask,
            drained_heap,
            drained_raw,
            drained_owned_raw,
            drained_singletons,
        ): (
            u64,
            u64,
            Vec<(StorageKey, Trackable)>,
            RawWriteArena,
            Vec<(Vec<u8>, Vec<u8>)>,
            Vec<(Vec<u8>, Vec<u8>)>,
        ) = {
            let mut child_state = child.shared.inner.write();
            let actual_raw_mask = child.shared.bulk_raw_prefix_mask.load(Ordering::Acquire);
            let actual_singleton_mask = child
                .shared
                .singleton_raw_prefix_mask
                .load(Ordering::Acquire);
            let drained_dict = if child_state.dictionary.is_empty() {
                Vec::new()
            } else if child_state.dictionary.len() <= INLINE_CAP {
                for entry in child_state.dictionary.drain() {
                    inline_buf[inline_len] = Some(entry);
                    inline_len += 1;
                }
                Vec::new()
            } else {
                child_state.dictionary.drain().collect()
            };
            let drained_raw = if child_state.bulk_raw_writes.is_empty() {
                RawWriteArena::new()
            } else {
                std::mem::take(&mut child_state.bulk_raw_writes)
            };
            let drained_owned_raw = if child_state.owned_raw_writes.is_empty() {
                Vec::new()
            } else {
                std::mem::take(&mut child_state.owned_raw_writes)
            };
            let drained_singletons = if child_state.singleton_raw_writes.is_empty() {
                Vec::new()
            } else {
                std::mem::take(&mut child_state.singleton_raw_writes)
            };
            child_state.live_cells.clear();
            child_state.state_root_dict_prefix_mask = 0;
            child_state.raw_write_index.get_mut().clear();
            child.shared.clear_dictionary_flags();
            child
                .shared
                .bulk_raw_prefix_mask
                .store(0, Ordering::Release);
            child
                .shared
                .singleton_raw_prefix_mask
                .store(0, Ordering::Release);
            (
                actual_raw_mask,
                actual_singleton_mask,
                drained_dict,
                drained_raw,
                drained_owned_raw,
                drained_singletons,
            )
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
        if !drained_raw.is_empty() {
            if self.can_stage_bulk_raw_writes() {
                self.merge_bulk_raw_arena(drained_raw, actual_raw_mask);
            } else {
                let wrapped: Vec<(StorageKey, StorageItem)> = drained_raw
                    .iter()
                    .map(|(k, v)| {
                        (
                            StorageKey::from_bytes(k),
                            StorageItem::from_bytes(v.to_vec()),
                        )
                    })
                    .collect();
                let _ = self.try_update_batch_uncached(wrapped);
            }
        }
        if !drained_owned_raw.is_empty() {
            if self.can_stage_bulk_raw_writes() {
                self.merge_owned_raw_entries(drained_owned_raw, actual_raw_mask);
            } else {
                let wrapped: Vec<(StorageKey, StorageItem)> = drained_owned_raw
                    .into_iter()
                    .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                    .collect();
                let _ = self.try_update_batch_uncached(wrapped);
            }
        }
        if !drained_singletons.is_empty() {
            if self.can_stage_bulk_raw_writes() {
                self.merge_singleton_raw_entries(drained_singletons, actual_singleton_mask);
            } else {
                let wrapped: Vec<(StorageKey, StorageItem)> = drained_singletons
                    .into_iter()
                    .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                    .collect();
                let _ = self.try_update_batch_uncached(wrapped);
            }
        }
    }

    /// Batch-merges a slice of child overlays in order under a single parent
    /// write lock whenever the fast-merge preconditions hold (used to commit
    /// consecutive conflict-free speculative HALT overlays in parallel execution).
    pub fn merge_from_children(&self, children: &[Arc<PersistenceDataCache>]) {
        if children.is_empty() {
            return;
        }
        if children.len() == 1 {
            self.merge_from_child(&children[0]);
            return;
        }
        self.refresh_if_store_changed();
        if self.read_only || self.has_on_update.load(Ordering::Acquire) {
            for child in children {
                self.merge_from_child(child);
            }
            return;
        }

        let can_stage_raw = self.can_stage_bulk_raw_writes();
        let mut deferred_deletes: Vec<StorageKey> = Vec::new();
        let mut state = self.shared.inner.write();
        for child in children {
            if Arc::ptr_eq(&self.shared, &child.shared) {
                continue;
            }
            // Load raw masks before dictionary_non_empty (reversing commit_writable's Release order).
            let singleton_mask = child
                .shared
                .singleton_raw_prefix_mask
                .load(Ordering::Acquire);
            let raw_mask = child.shared.bulk_raw_prefix_mask.load(Ordering::Acquire);
            let dict_non_empty = child.shared.dictionary_non_empty.load(Ordering::Acquire);
            if !dict_non_empty && raw_mask == 0 && singleton_mask == 0 {
                continue;
            }
            if !can_stage_raw && (raw_mask != 0 || singleton_mask != 0) {
                drop(state);
                for key in deferred_deletes.drain(..) {
                    self.apply_delete(&key);
                }
                self.merge_from_child(child);
                state = self.shared.inner.write();
                continue;
            }
            let mut child_state = child.shared.inner.write();
            let raw_present =
                !child_state.bulk_raw_writes.is_empty() || !child_state.owned_raw_writes.is_empty();
            let singleton_present = !child_state.singleton_raw_writes.is_empty();
            if !can_stage_raw && (raw_present || singleton_present) {
                drop(child_state);
                drop(state);
                for key in deferred_deletes.drain(..) {
                    self.apply_delete(&key);
                }
                self.merge_from_child(child);
                state = self.shared.inner.write();
                continue;
            }
            let actual_raw_mask = child.shared.bulk_raw_prefix_mask.load(Ordering::Acquire);
            let actual_singleton_mask = child
                .shared
                .singleton_raw_prefix_mask
                .load(Ordering::Acquire);
            if !child_state.dictionary.is_empty() {
                let len = child_state.dictionary.len();
                self.merge_entries_into_locked_state(
                    &mut state,
                    child_state.dictionary.drain(),
                    len,
                    &mut deferred_deletes,
                );
            }
            if !deferred_deletes.is_empty() {
                let bulk = if !child_state.bulk_raw_writes.is_empty() {
                    std::mem::take(&mut child_state.bulk_raw_writes)
                } else {
                    RawWriteArena::default()
                };
                let mut owned = if !child_state.owned_raw_writes.is_empty() {
                    std::mem::take(&mut child_state.owned_raw_writes)
                } else {
                    Vec::new()
                };
                let singletons = if !child_state.singleton_raw_writes.is_empty() {
                    std::mem::take(&mut child_state.singleton_raw_writes)
                } else {
                    Vec::new()
                };
                child_state.live_cells.clear();
                child_state.state_root_dict_prefix_mask = 0;
                child_state.raw_write_index.get_mut().clear();
                child.shared.clear_dictionary_flags();
                child
                    .shared
                    .bulk_raw_prefix_mask
                    .store(0, Ordering::Release);
                child
                    .shared
                    .singleton_raw_prefix_mask
                    .store(0, Ordering::Release);
                drop(child_state);
                drop(state);
                // Drain deferred deletes before merging raw writes from this or a later child
                // so a delete-then-raw-write (or later child's re-add) survives intact.
                for key in deferred_deletes.drain(..) {
                    self.apply_delete(&key);
                }
                state = self.shared.inner.write();
                if !bulk.is_empty() || !owned.is_empty() {
                    if !bulk.is_empty() {
                        self.demote_higher_tiers_to_bulk(&mut state);
                        state.bulk_raw_writes.append_arena(&bulk);
                    }
                    if !owned.is_empty() {
                        self.demote_singletons_to_owned(&mut state);
                        state.owned_raw_writes.append(&mut owned);
                    }
                    state.raw_write_index.get_mut().clear();
                    self.shared
                        .bulk_raw_prefix_mask
                        .fetch_or(actual_raw_mask, Ordering::Release);
                }
                if !singletons.is_empty() {
                    for (k, v) in singletons {
                        if let Some((_, existing_val)) = state
                            .singleton_raw_writes
                            .iter_mut()
                            .find(|(candidate, _)| candidate.as_slice() == k.as_slice())
                        {
                            *existing_val = v;
                        } else {
                            state.singleton_raw_writes.push((k, v));
                        }
                    }
                    self.shared
                        .singleton_raw_prefix_mask
                        .fetch_or(actual_singleton_mask, Ordering::Release);
                }
            } else {
                if raw_present {
                    if !child_state.bulk_raw_writes.is_empty() {
                        self.demote_higher_tiers_to_bulk(&mut state);
                        state
                            .bulk_raw_writes
                            .append_arena(&child_state.bulk_raw_writes);
                        child_state.bulk_raw_writes.clear();
                    }
                    if !child_state.owned_raw_writes.is_empty() {
                        self.demote_singletons_to_owned(&mut state);
                        state
                            .owned_raw_writes
                            .append(&mut child_state.owned_raw_writes);
                    }
                    state.raw_write_index.get_mut().clear();
                    self.shared
                        .bulk_raw_prefix_mask
                        .fetch_or(actual_raw_mask, Ordering::Release);
                }
                if singleton_present {
                    for (k, v) in child_state.singleton_raw_writes.drain(..) {
                        if let Some((_, existing_val)) = state
                            .singleton_raw_writes
                            .iter_mut()
                            .find(|(candidate, _)| candidate.as_slice() == k.as_slice())
                        {
                            *existing_val = v;
                        } else {
                            state.singleton_raw_writes.push((k, v));
                        }
                    }
                    self.shared
                        .singleton_raw_prefix_mask
                        .fetch_or(actual_singleton_mask, Ordering::Release);
                }
                // Clear child visibility only after parent state & masks are published.
                child_state.live_cells.clear();
                child_state.state_root_dict_prefix_mask = 0;
                child_state.raw_write_index.get_mut().clear();
                child.shared.clear_dictionary_flags();
                child
                    .shared
                    .bulk_raw_prefix_mask
                    .store(0, Ordering::Release);
                child
                    .shared
                    .singleton_raw_prefix_mask
                    .store(0, Ordering::Release);
                drop(child_state);
            }
        }
        drop(state);
        for key in deferred_deletes {
            self.apply_delete(&key);
        }
    }

    /// Creates an isolated writable fork backed by the same underlying store.
    ///
    /// The fork owns its write dictionary *and* its read cache. Sharing the
    /// parent's LRU would let speculative fork writes (and speculative reads
    /// that the parent can never invalidate) leak into the parent's view.
    pub fn fork_isolated(&self) -> Self {
        let state = self.shared.inner.read();
        let generation = self.shared.observed_generation.load(Ordering::Relaxed);
        let pending = self
            .shared
            .pending_native_writes_mask
            .load(Ordering::Relaxed);
        let mirrors = self.shared.overlay_mirrors_mask.load(Ordering::Relaxed);
        let singleton_mask = self
            .shared
            .singleton_raw_prefix_mask
            .load(Ordering::Relaxed);
        let cloned_state = InnerState {
            dictionary: state.dictionary.clone(),
            live_cells: InnerState::new().live_cells,
            bulk_raw_writes: state.bulk_raw_writes.clone(),
            owned_raw_writes: state.owned_raw_writes.clone(),
            singleton_raw_writes: state.singleton_raw_writes.clone(),
            raw_write_index: RwLock::new(RawWriteIndex::default()),
            state_root_dict_prefix_mask: state.state_root_dict_prefix_mask,
        };
        let fork_non_empty = !cloned_state.dictionary.is_empty();
        let mut fork_raw_mask = 0u64;
        for (k, _) in cloned_state.bulk_raw_writes.iter() {
            fork_raw_mask |= Self::raw_key_prefix_bit(k);
        }
        for (k, _) in &cloned_state.owned_raw_writes {
            fork_raw_mask |= Self::raw_key_prefix_bit(k);
        }
        drop(state);

        // A fork owns a private hot-key cache: its speculative fills are
        // discarded together with the fork, never observed by the parent.
        let hot_key_cache = self.config.enable_hot_key_cache.then(|| {
            let cache = Arc::new(HotKeyCache::new(
                self.config.hot_key_cache_capacity,
                HOT_KEY_CACHE_SHARDS,
            ));
            cache.ensure_generation(generation);
            cache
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
            shared: Arc::new(SharedCacheState::from_parts(
                cloned_state,
                generation,
                fork_non_empty,
                fork_raw_mask,
                singleton_mask,
                pending,
                mirrors,
            )),
            read_only: self.read_only,
            on_read,
            has_on_read: AtomicBool::new(self.has_on_read.load(Ordering::Acquire)),
            on_update,
            has_on_update: AtomicBool::new(self.has_on_update.load(Ordering::Acquire)),
            backing: self.backing.clone(),
            hot_key_cache,
            config: self.config,
            commit_apply: None,
            commit_parent: self.commit_parent.as_ref().map(Arc::clone),
            isolated_fork: true,
            generation_source: self.generation_source.as_ref().map(Arc::clone),
            store_token: self.store_token,
            access_observer: RwLock::new(observer),
            has_access_observer: AtomicBool::new(has_observer),
            state_reads_collector: RwLock::new(None),
            has_state_reads_collector: AtomicBool::new(false),
            benefits_from_prewarm: self.benefits_from_prewarm,
        }
    }
}
