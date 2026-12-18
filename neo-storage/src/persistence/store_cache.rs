//! Cache facade that fronts a `Store` or snapshot for smart-contract storage.

use super::{
    commit_profile::{StoreCommitProfiler, StoreCommitStage, StoreCommitTimer},
    data_cache::{
        DataCacheConfig, DataCacheError, DataCacheResult, PersistenceDataCache,
        PrefetchMetricsSnapshot, StoreSeekFn,
    },
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    seek_direction::SeekDirection,
    store::Store,
    store_snapshot::StoreSnapshot,
    track_state::TrackState,
};
use crate::error::StorageResult;
use crate::types::{StorageItem, StorageKey};
use std::sync::Arc;
use tracing::warn;

/// Represents a cache for the snapshot or database of the NEO blockchain.
type StoreGetFn = dyn Fn(&StorageKey) -> Option<StorageItem> + Send + Sync;
type StoreFindFn =
    dyn Fn(Option<&StorageKey>, SeekDirection) -> Vec<(StorageKey, StorageItem)> + Send + Sync;

/// Write-tracking cache fronting a [`Store`] or [`StoreSnapshot`].
pub struct StoreCache {
    data_cache: Arc<PersistenceDataCache>,
    store: Option<Arc<dyn Store>>,
    snapshot: Option<Arc<dyn StoreSnapshot>>,
    commit_profiler: Option<Arc<dyn StoreCommitProfiler>>,
}

impl std::fmt::Debug for StoreCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreCache")
            .field("data_cache", &self.data_cache)
            .field("has_store", &self.store.is_some())
            .field("has_snapshot", &self.snapshot.is_some())
            .field("has_commit_profiler", &self.commit_profiler.is_some())
            .finish_non_exhaustive()
    }
}

impl StoreCache {
    /// Initializes a new instance of the StoreCache class with a store.
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self::new_from_store(store, false)
    }

    /// Initializes a new instance of the StoreCache class with a store.
    pub fn new_from_store(store: Arc<dyn Store>, read_only: bool) -> Self {
        Self::new_from_store_with_config(store, read_only, DataCacheConfig::default())
    }

    /// Initializes a new instance with a store and custom configuration.
    pub fn new_from_store_with_config(
        store: Arc<dyn Store>,
        read_only: bool,
        config: DataCacheConfig,
    ) -> Self {
        let store_for_get = store.clone();
        let store_for_multi_get = store.clone();
        let store_for_find = store.clone();
        let store_for_seek = store.clone();
        let store_generation = store.clone();
        let store_get: Arc<StoreGetFn> =
            Arc::new(move |key: &StorageKey| store_for_get.try_get(key));
        let store_find: Arc<StoreFindFn> = Arc::new(move |prefix, direction| {
            store_for_find
                .find(prefix, direction)
                .collect::<Vec<(StorageKey, StorageItem)>>()
        });
        // Prefetch scans go through the bounded seek so the backing store stops
        // at the requested row count instead of materialising a whole prefix.
        let store_seek: Arc<StoreSeekFn> = Arc::new(move |prefix, start, direction, limit| {
            store_for_seek.seek_limited(prefix, start, direction, limit)
        });
        let mut data_cache = PersistenceDataCache::new_with_config(
            read_only,
            Some(store_get),
            Some(store_find),
            config,
        );
        data_cache.set_store_multi_get(move |keys| store_for_multi_get.try_multi_get(keys));
        data_cache.set_store_seek(move |prefix, start, direction, limit| {
            store_seek(prefix, start, direction, limit)
        });
        // A store-backed cache is a latest-state view: other writers may commit
        // to the same store, so cached reads must be revalidated against the
        // store's version before they are returned.
        data_cache.set_generation_source(move || store_generation.state_generation());
        Self {
            data_cache: Arc::new(data_cache),
            commit_profiler: None,
            store: Some(store),
            snapshot: None,
        }
    }

    /// Provides read-only access to the underlying in-memory data cache.
    pub fn data_cache(&self) -> &PersistenceDataCache {
        &self.data_cache
    }

    /// Returns a shared handle to the underlying data cache.
    ///
    /// Cloning the handle does not duplicate the overlay: unlike cloning
    /// [`PersistenceDataCache`], all handles keep sharing the same cache state so
    /// the transaction can still detect that it is the sole owner of that state.
    pub fn data_cache_arc(&self) -> Arc<PersistenceDataCache> {
        Arc::clone(&self.data_cache)
    }

    /// Returns the speculative prefetch counters.
    #[must_use]
    pub fn prefetch_metrics(&self) -> PrefetchMetricsSnapshot {
        self.data_cache.prefetch_metrics()
    }

    /// Initializes a new instance of the StoreCache class with a snapshot.
    pub fn new_from_snapshot(snapshot: Arc<dyn StoreSnapshot>) -> Self {
        Self::new_from_snapshot_with_config(snapshot, DataCacheConfig::default())
    }

    /// Initializes a new instance with a snapshot and custom cache configuration.
    pub fn new_from_snapshot_with_config(
        snapshot: Arc<dyn StoreSnapshot>,
        config: DataCacheConfig,
    ) -> Self {
        let snapshot_for_get = snapshot.clone();
        let snapshot_for_multi_get = snapshot.clone();
        let snapshot_for_multi_get_raw = snapshot.clone();
        let snapshot_for_find = snapshot.clone();
        let snapshot_for_seek = snapshot.clone();
        let snapshot_get: Arc<StoreGetFn> = Arc::new(move |key: &StorageKey| {
            key.with_serialized_bytes(|key_bytes| {
                snapshot_for_get
                    .try_get_bytes(key_bytes)
                    .map(StorageItem::from_bytes)
            })
        });
        let snapshot_find: Arc<StoreFindFn> = Arc::new(move |prefix, direction| {
            let prefix_bytes = prefix.map(|key| key.as_bytes().into_owned());
            snapshot_for_find
                .find(prefix_bytes.as_ref(), direction)
                .map(|(key, value)| (StorageKey::from_bytes(&key), StorageItem::from_bytes(value)))
                .collect::<Vec<(StorageKey, StorageItem)>>()
        });
        let snapshot_seek = move |prefix: Option<&StorageKey>,
                                  start: Option<&StorageKey>,
                                  direction: SeekDirection,
                                  limit: usize| {
            let prefix_bytes = prefix.map(|key| key.as_bytes().into_owned());
            let start_bytes = start.map(|key| key.as_bytes().into_owned());
            snapshot_for_seek
                .seek_limited_bytes(
                    prefix_bytes.as_deref(),
                    start_bytes.as_deref(),
                    direction,
                    limit,
                )
                .into_iter()
                .map(|(key, value)| (StorageKey::from_bytes(&key), StorageItem::from_bytes(value)))
                .collect()
        };
        let mut data_cache = PersistenceDataCache::new_with_config(
            false,
            Some(snapshot_get),
            Some(snapshot_find),
            config,
        );
        data_cache.set_benefits_from_prewarm(snapshot.benefits_from_prewarm());
        data_cache.set_store_multi_get(move |keys| {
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
            snapshot_for_multi_get
                .try_multi_get_bytes(&key_slices)
                .into_iter()
                .map(|opt| opt.map(StorageItem::from_bytes))
                .collect()
        });
        data_cache.set_store_multi_get_raw(move |raw_keys| {
            snapshot_for_multi_get_raw.try_multi_get_bytes(raw_keys)
        });
        data_cache.set_store_seek(snapshot_seek);
        data_cache.set_store_token(snapshot.store_token());
        data_cache.set_snapshot_generation(snapshot.store().state_generation());
        Self {
            data_cache: Arc::new(data_cache),
            commit_profiler: None,
            store: None,
            snapshot: Some(snapshot),
        }
    }

    /// Commits all changes.
    pub fn commit(&mut self) {
        if let Err(err) = self.try_commit() {
            warn!(target: "neo", error = ?err, "store cache commit failed");
        }
    }

    /// Attaches an observation-only profiler to subsequent commits.
    pub fn set_commit_profiler(&mut self, profiler: Option<Arc<dyn StoreCommitProfiler>>) {
        self.commit_profiler = profiler;
    }

    /// Commits all changes, returning an error if read-only.
    pub fn try_commit(&mut self) -> DataCacheResult {
        self.try_commit_inner(false)
    }

    /// Commits all changes when the owning transaction is being consumed,
    /// releasing an exclusively-owned snapshot's MVCC read pin right before a
    /// direct store commit so no redundant undo-log clone is allocated.
    pub(crate) fn try_commit_releasing_read_pin(&mut self) -> DataCacheResult {
        self.try_commit_inner(true)
    }

    fn try_commit_inner(&mut self, release_exclusive_pin: bool) -> DataCacheResult {
        if self.data_cache.is_read_only() {
            return Err(DataCacheError::ReadOnly);
        }

        if !self.data_cache.has_pending_changes() {
            if !release_exclusive_pin {
                self.data_cache.commit();
            }
            return Ok(());
        }

        let backing_store = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.store())
            .or_else(|| self.store.clone());
        if let Some(store_arc) = backing_store.as_ref() {
            let consumed_owned = release_exclusive_pin && self.data_cache.is_exclusively_owned();
            if consumed_owned
                && store_arc.supports_direct_commit()
                && let Some(snapshot) = self.snapshot.as_ref()
            {
                snapshot.release_read_pin();
            }
            if consumed_owned && store_arc.supports_owned_entry_commit() {
                let (entries, raw_puts) = self.data_cache.drain_owned_entry_changes();
                let result = store_arc.commit_owned_entry_changes(
                    entries,
                    raw_puts,
                    self.commit_profiler.as_deref(),
                );
                return match result {
                    Some(Ok(())) => Ok(()),
                    Some(Err(e)) => Err(DataCacheError::CommitFailed(e.to_string())),
                    None => Err(DataCacheError::CommitFailed(
                        "owned entry commit unsupported by backend".to_string(),
                    )),
                };
            }
            if let Some(commit_result) = if store_arc.supports_owned_raw_commit() {
                self.data_cache
                    .with_tracked_and_owned_raw_entries(|entries, raw_puts| {
                        store_arc.commit_tracked_and_owned_raw_entries(
                            entries,
                            raw_puts,
                            self.commit_profiler.as_deref(),
                        )
                    })
            } else {
                self.data_cache.with_tracked_and_raw_arena(
                    |entries, raw_puts, owned_puts, singletons| {
                        store_arc.commit_tracked_and_raw_arena(
                            entries,
                            raw_puts,
                            owned_puts,
                            singletons,
                            self.commit_profiler.as_deref(),
                        )
                    },
                )
            } {
                commit_result.map_err(|e| DataCacheError::CommitFailed(e.to_string()))?;
                if !release_exclusive_pin {
                    self.data_cache.commit();
                }
                return Ok(());
            }
        }

        let mut writer_snapshot = {
            let _stage = StoreCommitTimer::new(
                self.commit_profiler.as_deref(),
                StoreCommitStage::WriterSnapshotOpen,
            );
            if let Some(snapshot_arc) = self.snapshot.as_ref() {
                snapshot_arc.store().snapshot()
            } else if let Some(store_arc) = self.store.as_ref() {
                store_arc.snapshot()
            } else {
                let msg = "no backing store available for commit";
                warn!(target: "neo", "{msg}");
                return Err(DataCacheError::CommitFailed(msg.to_string()));
            }
        };

        if let Some(snapshot) = Arc::get_mut(&mut writer_snapshot) {
            snapshot.set_commit_profiler(self.commit_profiler.clone());
            {
                let _stage = StoreCommitTimer::new(
                    self.commit_profiler.as_deref(),
                    StoreCommitStage::ChangeApplication,
                );
                self.data_cache
                    .apply_tracked_to_writer(snapshot)
                    .map_err(|e| {
                        DataCacheError::CommitFailed(format!("storage write failed: {e}"))
                    })?;
            }
            snapshot
                .try_commit()
                .map_err(|e| DataCacheError::CommitFailed(e.to_string()))?;
            if !release_exclusive_pin {
                self.data_cache.commit();
            }
        } else {
            let msg = "unable to obtain mutable snapshot for commit; changes not persisted";
            warn!(target: "neo", "{msg}");
            return Err(DataCacheError::CommitFailed(msg.to_string()));
        }
        Ok(())
    }

    /// Gets an item from the cache or underlying store.
    pub fn get(&self, key: &StorageKey) -> Option<StorageItem> {
        self.data_cache.get(key)
    }

    /// Adds an item to the cache.
    pub fn add(&mut self, key: StorageKey, value: StorageItem) {
        let _ = self.try_add(key, value);
    }

    /// Adds an item to the cache, returning an error if the cache is read-only.
    pub fn try_add(&mut self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        self.data_cache.try_add(key, value)
    }

    /// Updates an item in the cache.
    pub fn update(&mut self, key: StorageKey, value: StorageItem) {
        let _ = self.try_update(key, value);
    }

    /// Updates an item in the cache, returning an error if the cache is read-only.
    pub fn try_update(&mut self, key: StorageKey, value: StorageItem) -> DataCacheResult {
        self.data_cache.try_update(key, value)
    }

    /// Deletes an item from the cache.
    pub fn delete(&mut self, key: StorageKey) {
        let _ = self.try_delete(key);
    }

    /// Deletes an item from the cache, returning an error if the cache is read-only.
    pub fn try_delete(&mut self, key: StorageKey) -> DataCacheResult {
        self.data_cache.try_delete(&key)
    }

    /// Finds items by key prefix.
    pub fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.data_cache.find(key_prefix, direction)
    }
}

/// Applies a slice of tracked cache modifications to the given `writer`.
pub fn apply_tracked<T>(
    tracked: &[(StorageKey, super::data_cache::Trackable)],
    writer: &mut T,
) -> StorageResult<()>
where
    T: super::write_store::WriteStore<Vec<u8>, Vec<u8>> + ?Sized,
{
    for (key, trackable) in tracked {
        match trackable.state {
            TrackState::Added | TrackState::Changed => {
                writer.put(key.to_array(), trackable.item.to_value())?;
            }
            TrackState::Deleted => writer.delete(key.to_array())?,
            TrackState::None | TrackState::NotFound => {}
        }
    }
    Ok(())
}

impl ReadOnlyStore for StoreCache {
    fn seek_limited(
        &self,
        key_prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Vec<(StorageKey, StorageItem)> {
        self.data_cache
            .seek_limited(key_prefix, start, direction, limit)
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for StoreCache {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        self.get(key)
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.data_cache.find(key_prefix, direction)
    }

    fn store_token(&self) -> usize {
        self.data_cache.store_token()
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for Arc<StoreCache> {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        (**self).try_get(key)
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        (**self).find(key_prefix, direction)
    }

    fn store_token(&self) -> usize {
        (**self).store_token()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::providers::MemoryStore;

    #[test]
    fn store_cache_from_snapshot_uses_bounded_seek_with_exclusive_cursor() {
        let store = Arc::new(MemoryStore::new());
        {
            let mut cache = StoreCache::new_from_store(store.clone(), false);
            for idx in 0..5u8 {
                cache.add(
                    StorageKey::new(7, vec![0xAA, idx]),
                    StorageItem::from_bytes(vec![idx]),
                );
            }
            cache.commit();
        }

        let mut snapshot = store.snapshot();
        // Also stage an uncommitted put & delete inside the snapshot overlay.
        {
            let excl = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
            excl.put(StorageKey::new(7, vec![0xAA, 1]).to_array(), vec![0x99])
                .unwrap();
            excl.delete(StorageKey::new(7, vec![0xAA, 3]).to_array())
                .unwrap();
        }

        let snap_cache = StoreCache::new_from_snapshot(snapshot);
        let prefix = StorageKey::new(7, vec![0xAA]);
        let start = StorageKey::new(7, vec![0xAA, 0]);
        let entries =
            snap_cache.seek_limited(Some(&prefix), Some(&start), SeekDirection::Forward, 2);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0.suffix(), &[0xAA, 1]);
        assert_eq!(&*entries[0].1.value_bytes(), &[0x99]);
        assert_eq!(entries[1].0.suffix(), &[0xAA, 2]);

        let tail = snap_cache.seek_limited(
            Some(&prefix),
            Some(&entries[1].0),
            SeekDirection::Forward,
            2,
        );
        // Key 3 was deleted in snapshot, so only Key 4 remains.
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].0.suffix(), &[0xAA, 4]);
    }
}
