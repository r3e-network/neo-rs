//! Cache facade that fronts a `Store` or snapshot for smart-contract storage.

use super::{
    commit_profile::{StoreCommitProfiler, StoreCommitStage, StoreCommitTimer},
    data_cache::{
        DataCacheConfig, DataCacheError, DataCacheResult, PersistenceDataCache, cache::StoreBacking,
    },
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    store::Store,
    store_snapshot::StoreSnapshot,
};
use crate::error::StorageResult;
use crate::types::{SeekDirection, StorageItem, StorageKey, TrackState};
use std::sync::Arc;
use tracing::warn;

/// Exact number of `Arc<dyn StoreSnapshot>` handles held internally by a
/// `StoreCache` constructed via `StoreCache::new_from_snapshot_with_config`:
/// 1 single handle inside [`PersistenceDataCache::backing`] (no wrapper closures).
const SNAPSHOT_INTERNAL_REFS: usize = 1;

/// Write-tracking cache fronting a [`Store`] or [`StoreSnapshot`].
pub struct StoreCache {
    data_cache: Arc<PersistenceDataCache>,
    commit_profiler: Option<Arc<dyn StoreCommitProfiler>>,
}

impl std::fmt::Debug for StoreCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreCache")
            .field("data_cache", &self.data_cache)
            .field("has_store", &self.data_cache.backing_store().is_some())
            .field(
                "has_snapshot",
                &self.data_cache.backing_snapshot().is_some(),
            )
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
    ///
    /// Keeps the sharded `HotKeyCache` enabled for persistent (`!is_in_memory`)
    /// stores such as `MdbxStore`.
    pub fn new_from_store(store: Arc<dyn Store>, read_only: bool) -> Self {
        let config = DataCacheConfig {
            enable_hot_key_cache: !store.is_in_memory(),
            ..DataCacheConfig::default()
        };
        Self::new_from_store_with_config(store, read_only, config)
    }

    /// Initializes a new instance with a store and custom configuration.
    pub fn new_from_store_with_config(
        store: Arc<dyn Store>,
        read_only: bool,
        config: DataCacheConfig,
    ) -> Self {
        let data_cache =
            PersistenceDataCache::new_with_backing(read_only, StoreBacking::Store(store), config);
        Self {
            data_cache: Arc::new(data_cache),
            commit_profiler: None,
        }
    }

    /// Initializes a new instance with a store reusing a shared
    /// generation-scoped [`HotKeyCache`](crate::persistence::HotKeyCache).
    pub fn new_from_store_with_shared_hot_key_cache(
        store: Arc<dyn Store>,
        read_only: bool,
        config: DataCacheConfig,
        shared_hot_key_cache: Arc<crate::persistence::HotKeyCache>,
    ) -> Self {
        let data_cache = PersistenceDataCache::new_with_backing_and_hot_key_cache(
            read_only,
            StoreBacking::Store(store),
            config,
            Some(shared_hot_key_cache),
        );
        Self {
            data_cache: Arc::new(data_cache),
            commit_profiler: None,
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

    /// Releases the backing snapshot's pinned MVCC read-only transaction if it
    /// has been held at least `max_age` (preventing long-lived RPC readers from
    /// blocking MDBX freelist page reclamation and triggering `MDBX_MAP_FULL`).
    ///
    /// Returns `true` when a pinned read transaction was released.
    pub fn release_read_pin_if_older_than(&self, max_age: std::time::Duration) -> bool {
        self.data_cache
            .backing_snapshot()
            .is_some_and(|snapshot| snapshot.release_read_pin_if_older_than(max_age))
    }

    /// Ensures the backing snapshot has a reusable read transaction before a
    /// sequence of reads (returning an error rather than panicking on saturation).
    pub fn try_prepare_read(&self) -> crate::error::StorageResult<()> {
        self.data_cache.try_prepare_read()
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
        let data_cache =
            PersistenceDataCache::new_with_backing(false, StoreBacking::Snapshot(snapshot), config);
        Self {
            data_cache: Arc::new(data_cache),
            commit_profiler: None,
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

    /// Returns `true` when the backing store supports infallible owned-entry
    /// commits (in-memory stores such as `MemoryStore`), allowing `commit_or_keep`
    /// to release its own exclusive MVCC snapshot pin before committing.
    #[inline]
    pub(crate) fn supports_infallible_owned_commit(&self) -> bool {
        let backing_store = self
            .data_cache
            .backing_snapshot()
            .map(|snapshot| snapshot.store())
            .or_else(|| self.data_cache.backing_store().cloned());
        backing_store
            .is_some_and(|store| store.is_in_memory() && store.supports_owned_entry_commit())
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

        let consumed_owned = release_exclusive_pin
            && Arc::strong_count(&self.data_cache) == 1
            && self.data_cache.is_exclusively_owned();

        if !self.data_cache.has_pending_changes() {
            if !consumed_owned {
                self.data_cache.commit();
            }
            return Ok(());
        }

        let backing_snapshot = self.data_cache.backing_snapshot();
        let backing_store = backing_snapshot
            .map(|snapshot| snapshot.store())
            .or_else(|| self.data_cache.backing_store().cloned());
        if let Some(store_arc) = backing_store.as_ref() {
            if consumed_owned
                && store_arc.supports_direct_commit()
                && let Some(snapshot) = backing_snapshot
                && Arc::strong_count(snapshot) == SNAPSHOT_INTERNAL_REFS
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
            if let Some(commit_result) = if consumed_owned && store_arc.supports_owned_raw_commit()
            {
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
                if !consumed_owned {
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
            if let Some(snapshot_arc) = self.data_cache.backing_snapshot() {
                snapshot_arc.store().snapshot()
            } else if let Some(store_arc) = self.data_cache.backing_store() {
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
            if !consumed_owned {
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

    #[test]
    fn snapshot_pin_release_respects_external_snapshot_holders() {
        let store = Arc::new(MemoryStore::new());
        let key = StorageKey::new(7, vec![0xBB]);
        {
            let mut init = StoreCache::new_from_store(store.clone(), false);
            init.add(key.clone(), StorageItem::from_bytes(vec![1]));
            init.commit();
        }

        // Exclusive snapshot refcount matches `SNAPSHOT_INTERNAL_REFS`.
        let exclusive_snap = store.snapshot();
        let exclusive_cache = StoreCache::new_from_snapshot(exclusive_snap);
        assert_eq!(
            Arc::strong_count(
                exclusive_cache
                    .data_cache
                    .backing_snapshot()
                    .expect("snapshot")
            ),
            SNAPSHOT_INTERNAL_REFS
        );

        // External clone must keep its MVCC read pin intact when a StoreTransaction commits.
        let shared_snap = store.snapshot();
        let mut tx = crate::persistence::StoreTransaction::from_snapshot(Arc::clone(&shared_snap));
        tx.cache_mut()
            .update(key.clone(), StorageItem::from_bytes(vec![2]));
        tx.commit().expect("commit");
        assert_eq!(
            shared_snap.try_get_bytes(&key.to_array()),
            Some(vec![1]),
            "external snapshot holder must retain its pre-commit MVCC view"
        );
        assert!(!exclusive_cache.release_read_pin_if_older_than(std::time::Duration::ZERO));
    }

    #[test]
    fn shared_data_cache_clone_clears_pending_changes_on_tx_commit() {
        let store = Arc::new(MemoryStore::new());
        let key = StorageKey::new(7, vec![0xCC]);
        let snap = store.snapshot();
        let mut tx = crate::persistence::StoreTransaction::from_snapshot(snap);
        let surviving_clone = tx.cache().data_cache().clone();
        tx.cache_mut()
            .add(key.clone(), StorageItem::from_bytes(vec![42]));
        tx.cache_mut()
            .data_cache()
            .stage_bulk_raw_write(vec![0xF1, 1], vec![9])
            .expect("stage raw write");
        assert!(surviving_clone.has_pending_changes());

        tx.commit().expect("commit");
        assert!(
            !surviving_clone.has_pending_changes(),
            "surviving clone must not be left half-committed after StoreTransaction::commit"
        );
        assert_eq!(store.try_get(&key), Some(StorageItem::from_bytes(vec![42])));
        assert_eq!(store.try_get(&vec![0xF1, 1]), Some(vec![9]));
    }
}
