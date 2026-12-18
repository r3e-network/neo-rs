
use super::*;
use std::sync::atomic::AtomicBool;
struct SyncReadOptions(mem::ManuallyDrop<ReadOptions>);

// SAFETY: `ReadOptions` is configured once at snapshot creation and passed only
// as immutable `&ReadOptions` (`const rocksdb_readoptions_t*`) into thread-safe
// RocksDB point-read / multi-get C FFI calls. It is explicitly dropped before
// `snapshot` and `db` in `RocksDbSnapshot::drop`.
unsafe impl Send for SyncReadOptions {}
unsafe impl Sync for SyncReadOptions {}

/// Overlay snapshot over a `RocksDbStore`: buffered writes staged in memory,
/// reads served from pending changes and a DB point-in-time, and an
/// all-or-nothing `try_commit`.
///
/// # Drop order invariant (R08)
///
/// `snapshot` MUST be released before `db` (the `Arc<DB>`) is freed.
/// `DbSnapshot::drop` calls `release_snapshot` on its parent `DB`; if the
/// `Arc` were released first and this were the last owner, the database would
/// be freed and the subsequent `release_snapshot` would be a use-after-free.
///
/// `snapshot` is wrapped in `ManuallyDrop` and released explicitly in the
/// `Drop` impl below, which runs before Rust auto-drops any other field.
/// This makes the invariant self-documenting and independent of field
/// declaration order.
#[allow(dead_code)] // Field order is intentional; see drop-order invariant above.
pub struct RocksDbSnapshot {
    /// Wrapped in `ManuallyDrop` so the explicit `Drop` impl can release it
    /// before `db` is freed. Do not reorder or unwrap without updating `Drop`.
    snapshot: mem::ManuallyDrop<DbSnapshot<'static>>,
    /// Pre-configured `ReadOptions` bound to `snapshot`, reused across point reads.
    point_read_options: SyncReadOptions,
    pending_changes: Mutex<FastHashMap<Vec<u8>, Option<Vec<u8>>, FastStorageHashBuilder>>,
    has_pending_changes: AtomicBool,
    /// Optional read cache for this snapshot
    read_cache: Option<Arc<StorageReadCache>>,
    /// Read-ahead configuration
    read_ahead_config: ReadAheadConfig,
    db: Arc<DB>,
    store: Arc<RocksDbStore>,
    pub(super) store_view: Arc<dyn Store>,
    commit_profiler: Option<Arc<dyn StoreCommitProfiler>>,
}

impl std::fmt::Debug for RocksDbSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RocksDbSnapshot")
            .field("path", &self.db.path())
            .field(
                "has_pending_changes",
                &self.has_pending_changes.load(Ordering::Relaxed),
            )
            .field("has_read_cache", &self.read_cache.is_some())
            .field("read_ahead_config", &self.read_ahead_config)
            .field("has_commit_profiler", &self.commit_profiler.is_some())
            .finish_non_exhaustive()
    }
}

/// Pending writes ordered by key, ascending.
///
/// A `WriteBatch` reaches the memtable in batch order. The memtable keeps a
/// search hint (its "splice") that is reused only while each key lands in the
/// same gap of the skip list as the previous one, so an ordered batch inserts
/// neighbouring rows - storage keys share their contract-id prefix - without
/// re-searching the list. Hash-keyed rows (MPT nodes) stay randomly distributed
/// and gain nothing from the order. Keys are unique in the map, so the order
/// cannot change which value wins.
pub(super) fn ordered_pending_writes<'a, M>(
    pending: &'a M,
) -> Vec<(&'a Vec<u8>, &'a Option<Vec<u8>>)>
where
    &'a M: IntoIterator<Item = (&'a Vec<u8>, &'a Option<Vec<u8>>)>,
{
    let mut ordered: Vec<(&Vec<u8>, &Option<Vec<u8>>)> = pending.into_iter().collect();
    ordered.sort_unstable_by_key(|(left, _)| *left);
    ordered
}

impl RocksDbSnapshot {
    pub(super) fn new(
        db: Arc<DB>,
        store: Arc<RocksDbStore>,
        read_cache: Option<Arc<StorageReadCache>>,
        read_ahead_config: ReadAheadConfig,
    ) -> Self {
        let snapshot = Self::create_snapshot(&db);
        let point_read_options = SyncReadOptions(mem::ManuallyDrop::new(
            Self::build_point_read_options(&snapshot, &read_ahead_config),
        ));

        Self {
            snapshot: mem::ManuallyDrop::new(snapshot),
            point_read_options,
            pending_changes: Mutex::new(FastHashMap::with_hasher(FastStorageHashBuilder)),
            has_pending_changes: AtomicBool::new(false),
            read_cache,
            read_ahead_config,
            db,
            store_view: store.clone(),
            store,
            commit_profiler: None,
        }
    }

    fn create_snapshot(db: &Arc<DB>) -> DbSnapshot<'static> {
        // Create a snapshot using a `'static` DB reference while keeping the Arc alive.
        let db_ptr = Arc::into_raw(db.clone());
        let snapshot = unsafe {
            // SAFETY: `db_ptr` comes from an Arc clone that stays alive for this scope.
            // The `RocksDbSnapshot` struct also owns an `Arc<DB>`, so the DB outlives
            // the snapshot. We immediately balance the raw Arc below.
            let static_db: &'static DB = &*db_ptr;
            static_db.snapshot()
        };
        // Balance Arc::into_raw to avoid leaking the temporary clone.
        unsafe {
            Arc::from_raw(db_ptr);
        }
        snapshot
    }

    fn read_options(&self) -> ReadOptions {
        provider::build_read_options(Some(&*self.snapshot), &self.read_ahead_config)
    }

    fn build_point_read_options(
        snapshot: &DbSnapshot<'static>,
        read_ahead_config: &ReadAheadConfig,
    ) -> ReadOptions {
        let mut options = ReadOptions::default();
        options.set_snapshot(snapshot);
        options.set_verify_checksums(read_ahead_config.verify_checksums);
        options.fill_cache(read_ahead_config.fill_cache);
        options.set_pin_data(true);
        options
    }

    fn pending_change(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        if !self.has_pending_changes.load(Ordering::Acquire) {
            return None;
        }
        self.pending_changes.lock().get(key).cloned()
    }

    fn merged_entries(
        &self,
        key_prefix: Option<&[u8]>,
        upper_prefix: Option<&[u8]>,
        direction: SeekDirection,
    ) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
        if !self.has_pending_changes.load(Ordering::Acquire) {
            return None;
        }
        let prefix = key_prefix.unwrap_or(&[]);
        let upper_bound =
            upper_prefix.and_then(|upper| provider::bounded_upper_key(key_prefix, upper));
        let pending_changes = {
            let pending = self.pending_changes.lock();
            if pending.is_empty() {
                return None;
            }
            let filtered = pending
                .iter()
                .filter(|(key, _)| {
                    key.starts_with(prefix)
                        && upper_bound
                            .as_ref()
                            .is_none_or(|upper| key.as_slice() < upper.as_slice())
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Vec<_>>();
            if filtered.is_empty() {
                return None;
            }
            filtered
        };

        let mut items = BTreeMap::new();
        if let Some(upper) = upper_prefix {
            if let Some(iterator) = provider::reverse_bounded_prefix_iterator(
                self.db.as_ref(),
                Some(self.read_options()),
                key_prefix,
                upper,
                &self.read_ahead_config,
            ) {
                for res in iterator {
                    let (key, value) = match res {
                        Ok(entry) => entry,
                        Err(err) => fail_fast_read("snapshot iterator", &err),
                    };
                    let key_vec = key.to_vec();
                    if !prefix.is_empty() && !key_vec.starts_with(prefix) {
                        break;
                    }
                    if let Some(upper) = upper_bound.as_ref()
                        && key_vec.as_slice() >= upper.as_slice()
                    {
                        continue;
                    }
                    items.insert(key_vec, value.to_vec());
                }
            }
        } else {
            let iterator = provider::iterator_from(
                self.db.as_ref(),
                Some(self.read_options()),
                prefix,
                SeekDirection::Forward,
                &self.read_ahead_config,
            );
            for res in iterator {
                let (key, value) = match res {
                    Ok(entry) => entry,
                    // R11: an iterator error means the merged view is incomplete.
                    // Silently skipping the row would let callers treat absent
                    // data as authoritative, so the scan fails closed instead.
                    Err(err) => fail_fast_read("snapshot iterator", &err),
                };
                let key_vec = key.to_vec();
                if !prefix.is_empty() && !key_vec.starts_with(prefix) {
                    break;
                }
                if let Some(upper) = upper_bound.as_ref()
                    && key_vec.as_slice() >= upper.as_slice()
                {
                    continue;
                }
                items.insert(key_vec, value.to_vec());
            }
        }

        for (key, value) in pending_changes {
            if let Some(value) = value {
                items.insert(key, value);
            } else {
                items.remove(&key);
            }
        }

        let mut entries: Vec<_> = items.into_iter().collect();
        if direction == SeekDirection::Backward {
            entries.reverse();
        }
        Some(entries)
    }

    fn commit_pending(
        &mut self,
        force_durable: bool,
    ) -> crate::persistence::store_snapshot::SnapshotCommitResult {
        if !self.has_pending_changes.load(Ordering::Acquire) {
            return Ok(());
        }
        if self.pending_changes.get_mut().is_empty() {
            self.has_pending_changes.store(false, Ordering::Release);
            return Ok(());
        }

        let mut write_opts = WriteOptions::default();
        let mut wal_disabled = false;
        if force_durable {
            write_opts.set_sync(true);
        } else {
            let batch_config = self.store.batch_config.read();
            write_opts.set_sync(batch_config.sync_on_flush);
            if batch_config.disable_wal {
                write_opts.disable_wal(true);
                wal_disabled = true;
            }
        }

        let batch = {
            let _stage = StoreCommitTimer::new(
                self.commit_profiler.as_deref(),
                StoreCommitStage::WriteBatchBuild,
            );
            let mut batch = WriteBatch::default();
            let pending = self.pending_changes.get_mut();
            for (key, value) in ordered_pending_writes(pending) {
                match value {
                    Some(val) => batch.put(key, val),
                    None => batch.delete(key),
                }
            }
            batch
        };

        let write_result = {
            let _stage = StoreCommitTimer::new(
                self.commit_profiler.as_deref(),
                StoreCommitStage::DatabaseWrite,
            );
            self.db.write_opt(batch, &write_opts)
        };
        if let Err(err) = write_result {
            error!(target: "neo", error = %err, durable = force_durable, "rocksdb snapshot commit failed");
            return Err(StorageError::CommitFailed(format!(
                "RocksDB write failed: {err}"
            )));
        }
        if wal_disabled {
            // No WAL record exists for this commit, so it only becomes durable
            // once the memtable is flushed.
            self.store
                .wal_disabled_write_gen
                .fetch_add(1, Ordering::AcqRel);
        }

        // Invalidate only after the atomic database write succeeds. Invalidating
        // before the write lets a concurrent latest-state read repopulate the
        // cache with the old value, which would then survive the commit. The
        // generation bump also prevents an in-flight read that already fetched
        // the pre-commit value from publishing it afterwards.
        {
            let _stage = StoreCommitTimer::new(
                self.commit_profiler.as_deref(),
                StoreCommitStage::CacheInvalidation,
            );
            self.store.invalidate_read_cache_raw(
                self.pending_changes.get_mut().keys().map(Vec::as_slice),
            );
        }
        self.pending_changes.get_mut().clear();
        self.has_pending_changes.store(false, Ordering::Release);
        Ok(())
    }
}

impl Drop for RocksDbSnapshot {
    fn drop(&mut self) {
        // SAFETY: Drop the RocksDB snapshot before releasing the Arc<DB>.
        // `snapshot` holds a `'static` borrow of the DB; `DbSnapshot::drop`
        // calls `release_snapshot` on the underlying rocksdb::DB. If `db`
        // (the Arc) were freed first and this were the last owner, the DB
        // allocation would be gone and `release_snapshot` would access freed
        // memory (use-after-free, R08). ManuallyDrop lets us call
        // `drop_in_place` here, before Rust auto-drops `db` and `store`.
        // SAFETY: Drop `point_read_options` (which borrows `snapshot`) first,
        // then drop `snapshot` before releasing `db` (R08).
        unsafe {
            mem::ManuallyDrop::drop(&mut self.point_read_options.0);
            mem::ManuallyDrop::drop(&mut self.snapshot);
        }
        // `db` and `store` are dropped subsequently in declaration order.
    }
}

impl RocksDbSnapshot {
    fn try_get_slice(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(change) = self.pending_change(key) {
            return change;
        }

        match self.db.get_pinned_opt(key, &self.point_read_options.0) {
            Ok(Some(value)) => Some(value.as_ref().to_vec()),
            Ok(None) => None,
            Err(err) => fail_fast_read("snapshot get", &err),
        }
    }
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for RocksDbSnapshot {
    // Every snapshot of a store shares its `db` handle, so views over one
    // database agree on the token while distinct databases never collide. The
    // store handle itself is re-created per snapshot and cannot identify it.
    fn store_token(&self) -> usize {
        Arc::as_ptr(&self.db) as usize
    }

    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.try_get_slice(key.as_slice())
    }

    fn try_multi_get(&self, keys: &[Vec<u8>]) -> Vec<Option<Vec<u8>>> {
        let slices: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        self.try_multi_get_bytes(&slices)
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        if let Some(items) = self.merged_entries(key_prefix.map(Vec::as_slice), None, direction) {
            return Box::new(items.into_iter());
        }

        scan_rows(
            self.db.as_ref(),
            Some(self.read_options()),
            key_prefix.map(Vec::as_slice),
            direction,
            &self.read_ahead_config,
            "snapshot iterator",
        )
    }

    fn find_backward_from(
        &self,
        key_prefix: Option<&Vec<u8>>,
        upper_bound_prefix: &Vec<u8>,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        if let Some(items) = self.merged_entries(
            key_prefix.map(Vec::as_slice),
            Some(upper_bound_prefix.as_slice()),
            SeekDirection::Backward,
        ) {
            return Box::new(items.into_iter());
        }

        let Some(iterator) = provider::reverse_bounded_prefix_iterator(
            self.db.as_ref(),
            Some(self.read_options()),
            key_prefix.map(Vec::as_slice),
            upper_bound_prefix.as_slice(),
            &self.read_ahead_config,
        ) else {
            return Box::new(std::iter::empty());
        };
        Box::new(iterator.map(|res| match res {
            Ok((key, value)) => (key.to_vec(), value.to_vec()),
            Err(err) => fail_fast_read("snapshot iterator", &err),
        }))
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for RocksDbSnapshot {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        // R10: a snapshot reads its own historical view and must not consult
        // or populate the shared latest-state cache.
        key.with_serialized_bytes(|raw| self.try_get_slice(raw).map(StorageItem::from_bytes))
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(StorageKey::to_array);

        if let Some(items) = self.merged_entries(prefix_bytes.as_deref(), None, direction) {
            // R10: snapshot views must not populate the shared latest-state
            // read cache.
            return Box::new(items.into_iter().map(|(key_vec, value)| {
                let storage_key = StorageKey::from_bytes(&key_vec);
                let storage_item = StorageItem::from_bytes(value);
                (storage_key, storage_item)
            }));
        }

        Box::new(
            scan_rows(
                self.db.as_ref(),
                Some(self.read_options()),
                prefix_bytes.as_deref(),
                direction,
                &self.read_ahead_config,
                "snapshot iterator",
            )
            .map(|(key_vec, value)| {
                (
                    StorageKey::from_bytes(&key_vec),
                    StorageItem::from_bytes(value),
                )
            }),
        )
    }
}

impl ReadOnlyStore for RocksDbSnapshot {}

impl WriteStore<Vec<u8>, Vec<u8>> for RocksDbSnapshot {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.pending_changes.get_mut().insert(key, None);
        self.has_pending_changes.store(true, Ordering::Release);
        Ok(())
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.pending_changes.get_mut().insert(key, Some(value));
        self.has_pending_changes.store(true, Ordering::Release);
        Ok(())
    }
}

impl StoreSnapshot for RocksDbSnapshot {
    fn try_get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.try_get_slice(key)
    }

    fn seek_limited_bytes(
        &self,
        key_prefix: Option<&[u8]>,
        start: Option<&[u8]>,
        direction: SeekDirection,
        limit: usize,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        if limit == 0 {
            return Vec::new();
        }

        // Bounded merge path when overlay pending changes exist: avoid scanning the
        // entire prefix in `merged_entries`; fetch only up to `limit + delete_count`
        // matching rows from RocksDB and merge with filtered pending changes.
        if self.has_pending_changes.load(Ordering::Acquire) {
            let mut pending_filtered: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
            let mut matching_deletes = 0usize;
            {
                let pending = self.pending_changes.lock();
                for (key, value) in pending.iter() {
                    if let Some(prefix) = key_prefix
                        && !key.starts_with(prefix)
                    {
                        continue;
                    }
                    if let Some(cursor) = start {
                        let outside = match direction {
                            SeekDirection::Forward => key.as_slice() <= cursor,
                            SeekDirection::Backward => key.as_slice() >= cursor,
                        };
                        if outside {
                            continue;
                        }
                    }
                    if value.is_none() {
                        matching_deletes = matching_deletes.saturating_add(1);
                    }
                    pending_filtered.insert(key.clone(), value.clone());
                }
            }
            if !pending_filtered.is_empty() {
                let db_limit = limit.saturating_add(matching_deletes);
                let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
                match direction {
                    SeekDirection::Forward => {
                        let out_of_range = key_prefix.zip(start).is_some_and(|(prefix, cursor)| {
                            provider::prefix_successor(prefix)
                                .is_some_and(|upper| cursor >= upper.as_slice())
                        });
                        if !out_of_range {
                            let seek = match (key_prefix, start) {
                                (Some(prefix), Some(cursor)) if cursor > prefix => cursor,
                                (Some(prefix), _) => prefix,
                                (None, Some(cursor)) => cursor,
                                (None, None) => &[],
                            };
                            for res in provider::iterator_from(
                                self.db.as_ref(),
                                Some(self.read_options()),
                                seek,
                                SeekDirection::Forward,
                                &self.read_ahead_config,
                            ) {
                                let (key, value) = match res {
                                    Ok(entry) => entry,
                                    Err(err) => fail_fast_read("snapshot iterator", &err),
                                };
                                if let Some(prefix) = key_prefix
                                    && !key.starts_with(prefix)
                                {
                                    break;
                                }
                                if let Some(cursor) = start
                                    && key.as_ref() <= cursor
                                {
                                    continue;
                                }
                                merged.insert(key.to_vec(), value.to_vec());
                                if merged.len() >= db_limit {
                                    break;
                                }
                            }
                        }
                    }
                    SeekDirection::Backward => {
                        let out_of_range = key_prefix
                            .zip(start)
                            .is_some_and(|(prefix, cursor)| cursor <= prefix);
                        if !out_of_range {
                            let from = match (key_prefix, start) {
                                (Some(prefix), Some(cursor))
                                    if provider::prefix_successor(prefix)
                                        .is_some_and(|upper| cursor >= upper.as_slice()) =>
                                {
                                    None
                                }
                                (_, cursor) => cursor,
                            };
                            for res in provider::reverse_prefix_iterator_from(
                                self.db.as_ref(),
                                Some(self.read_options()),
                                key_prefix.unwrap_or(&[]),
                                from,
                                &self.read_ahead_config,
                            ) {
                                let (key, value) = match res {
                                    Ok(entry) => entry,
                                    Err(err) => fail_fast_read("snapshot iterator", &err),
                                };
                                if let Some(prefix) = key_prefix
                                    && !key.starts_with(prefix)
                                {
                                    break;
                                }
                                if let Some(cursor) = start
                                    && key.as_ref() >= cursor
                                {
                                    continue;
                                }
                                merged.insert(key.to_vec(), value.to_vec());
                                if merged.len() >= db_limit {
                                    break;
                                }
                            }
                        }
                    }
                }
                for (key, value) in pending_filtered {
                    if let Some(value) = value {
                        merged.insert(key, value);
                    } else {
                        merged.remove(&key);
                    }
                }
                return match direction {
                    SeekDirection::Forward => merged.into_iter().take(limit).collect(),
                    SeekDirection::Backward => merged.into_iter().rev().take(limit).collect(),
                };
            }
        }

        let mut entries = Vec::with_capacity(limit.min(64));
        let push = |key_vec: Vec<u8>, value: Vec<u8>, entries: &mut Vec<_>| {
            if let Some(prefix) = key_prefix
                && !key_vec.starts_with(prefix)
            {
                return false;
            }
            if let Some(cursor) = start {
                let outside = match direction {
                    SeekDirection::Forward => key_vec.as_slice() <= cursor,
                    SeekDirection::Backward => key_vec.as_slice() >= cursor,
                };
                if outside {
                    return true;
                }
            }
            entries.push((key_vec, value));
            true
        };

        match direction {
            SeekDirection::Forward => {
                if let (Some(prefix), Some(cursor)) = (key_prefix, start)
                    && provider::prefix_successor(prefix)
                        .is_some_and(|upper| cursor >= upper.as_slice())
                {
                    return Vec::new();
                }
                let seek = match (key_prefix, start) {
                    (Some(prefix), Some(cursor)) if cursor > prefix => cursor,
                    (Some(prefix), _) => prefix,
                    (None, Some(cursor)) => cursor,
                    (None, None) => &[],
                };
                for res in provider::iterator_from(
                    self.db.as_ref(),
                    Some(self.read_options()),
                    seek,
                    SeekDirection::Forward,
                    &self.read_ahead_config,
                ) {
                    let (key, value) = match res {
                        Ok(entry) => entry,
                        Err(err) => fail_fast_read("snapshot iterator", &err),
                    };
                    if !push(key.to_vec(), value.to_vec(), &mut entries) {
                        break;
                    }
                    if entries.len() == limit {
                        break;
                    }
                }
            }
            SeekDirection::Backward => {
                if let (Some(prefix), Some(cursor)) = (key_prefix, start)
                    && cursor <= prefix
                {
                    return Vec::new();
                }
                let from = match (key_prefix, start) {
                    (Some(prefix), Some(cursor))
                        if provider::prefix_successor(prefix)
                            .is_some_and(|upper| cursor >= upper.as_slice()) =>
                    {
                        None
                    }
                    (_, cursor) => cursor,
                };
                for res in provider::reverse_prefix_iterator_from(
                    self.db.as_ref(),
                    Some(self.read_options()),
                    key_prefix.unwrap_or(&[]),
                    from,
                    &self.read_ahead_config,
                ) {
                    let (key, value) = match res {
                        Ok(entry) => entry,
                        Err(err) => fail_fast_read("snapshot iterator", &err),
                    };
                    if !push(key.to_vec(), value.to_vec(), &mut entries) {
                        break;
                    }
                    if entries.len() == limit {
                        break;
                    }
                }
            }
        }

        entries
    }

    fn benefits_from_prewarm(&self) -> bool {
        true
    }

    fn try_multi_get_bytes(&self, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if keys.len() == 1 {
            return vec![self.try_get_slice(keys[0])];
        }

        let mut results = vec![None; keys.len()];
        let mut miss_indices = Vec::new();
        let mut miss_keys = Vec::new();

        if self.has_pending_changes.load(Ordering::Acquire) {
            let pending = self.pending_changes.lock();
            for (idx, &key) in keys.iter().enumerate() {
                if let Some(change) = pending.get(key) {
                    results[idx] = change.clone();
                } else {
                    miss_indices.push(idx);
                    miss_keys.push(key);
                }
            }
        } else {
            miss_indices.extend(0..keys.len());
            miss_keys.extend_from_slice(keys);
        }

        if miss_keys.is_empty() {
            return results;
        }

        if let Some(cf) = self.db.cf_handle(rocksdb::DEFAULT_COLUMN_FAMILY_NAME) {
            let mut order: Vec<usize> = (0..miss_keys.len()).collect();
            order.sort_unstable_by(|&a, &b| miss_keys[a].cmp(miss_keys[b]));
            let fetched = self.db.batched_multi_get_cf_opt(
                &cf,
                order.iter().map(|&pos| miss_keys[pos]),
                true,
                &self.point_read_options.0,
            );
            for (pos, res) in order.into_iter().zip(fetched) {
                let idx = miss_indices[pos];
                results[idx] = match res {
                    Ok(Some(value)) => Some(value.as_ref().to_vec()),
                    Ok(None) => None,
                    Err(err) => fail_fast_read("snapshot multi_get", &err),
                };
            }
        } else {
            let fetched = self.db.multi_get_opt(miss_keys, &self.point_read_options.0);
            for (idx, res) in miss_indices.into_iter().zip(fetched) {
                results[idx] = match res {
                    Ok(value) => value,
                    Err(err) => fail_fast_read("snapshot multi_get", &err),
                };
            }
        }

        results
    }

    fn store(&self) -> Arc<dyn Store> {
        self.store_view.clone()
    }

    fn try_commit(&mut self) -> crate::persistence::store_snapshot::SnapshotCommitResult {
        self.commit_pending(false)
    }

    fn set_commit_profiler(&mut self, profiler: Option<Arc<dyn StoreCommitProfiler>>) {
        self.commit_profiler = profiler;
    }

    fn try_commit_durable(&mut self) -> crate::persistence::store_snapshot::SnapshotCommitResult {
        self.commit_pending(true)
    }
}
