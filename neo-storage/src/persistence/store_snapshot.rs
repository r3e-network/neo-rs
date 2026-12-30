use super::{
    commit_profile::StoreCommitProfiler, read_only_store::ReadOnlyStoreGeneric, store::Store,
    write_store::WriteStore,
};
use crate::error::{StorageError, StorageResult};
use crate::types::{SeekDirection, StorageItem, StorageKey};
use std::sync::Arc;

/// Result type for snapshot commit operations.
pub type SnapshotCommitResult = Result<(), StorageError>;

/// Owned key/value rows returned by a raw store scan.
pub type RawScanRows = Vec<(Vec<u8>, Vec<u8>)>;

/// Default maximum age for a pinned backend read-only transaction (e.g., MDBX
/// MVCC RO txn) backing an RPC snapshot before freelist-bloat protection
/// recommends releasing its pin.
pub const DEFAULT_RPC_MAX_RO_TXN_AGE: std::time::Duration = std::time::Duration::from_secs(5);

/// This interface provides methods for reading, writing, and committing from/to snapshot.
pub trait StoreSnapshot:
    ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> + WriteStore<Vec<u8>, Vec<u8>> + Send + Sync
{
    /// Reads the value associated with raw serialized key bytes without
    /// requiring callers to allocate an owned `Vec<u8>`.
    fn try_get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.try_get(&key.to_vec())
    }

    /// Passes the raw value bytes for `key` directly to `visitor` without
    /// allocating an owned `Vec<u8>` when the backend supports borrowed reads
    /// (such as MDBX mmap pages, RocksDB pinned slices, or in-memory maps).
    ///
    /// Returns `true` when the key exists and `visitor` was invoked.
    /// `visitor` must not re-enter this snapshot (neither reads nor writes), as
    /// backends may hold non-reentrant transaction or lock guards across the callback.
    fn with_raw_value_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        if let Some(bytes) = self.try_get_bytes(key) {
            visitor(&bytes);
            true
        } else {
            false
        }
    }

    /// Fast RPC presence check in this view. An indexed value can still fail
    /// to load or decode. Never use this as an integrity check.
    fn has_record_bytes(&self, key: &[u8]) -> bool {
        self.with_raw_value_bytes(key, &mut |_| {})
    }

    /// Reads a batch of raw serialized keys in caller order, returning `None` for
    /// missing keys.
    fn try_multi_get_bytes(&self, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
        keys.iter().map(|key| self.try_get_bytes(key)).collect()
    }

    /// Collects all entries matching `prefix` in `direction`. Backends backed by
    /// MVCC cursors may hold one transaction/cursor across the entire scan.
    fn find_all_bytes(&self, prefix: Option<&[u8]>, direction: SeekDirection) -> RawScanRows {
        let owned_prefix = prefix.map(<[u8]>::to_vec);
        self.find(owned_prefix.as_ref(), direction).collect()
    }

    /// Returns `true` when batched pre-execution `multi_get` warming reduces I/O
    /// or lock latency (true for disk-backed engines like RocksDB; false for
    /// in-memory maps where prewarming into an overlay dictionary is pure overhead).
    fn benefits_from_prewarm(&self) -> bool {
        false
    }

    /// Returns a linearizable MVCC snapshot epoch identifier when the snapshot
    /// is pinned to an immutable backend read view with no pending writes.
    ///
    /// Two snapshots from the same store return equal epochs only when they
    /// observe the exact same committed database state. Callers must treat
    /// `None` as unpinned / mutable and fall back to reading storage directly.
    fn mvcc_epoch(&self) -> Option<u64> {
        None
    }

    /// Identifies the exact pinned read view for a node-local RPC result.
    /// Compare only within the same store, before adding any cache overlay.
    /// Unpinned snapshots and snapshots with pending writes cannot be reused.
    fn pinned_rpc_view(&self) -> Option<(usize, u64)> {
        let epoch = self.mvcc_epoch()?;
        let token = self.store_token();
        (token != 0).then_some((token, epoch))
    }

    /// Identity of a pinned in-memory store since its last reset for metadata
    /// lookups that still read the deployment's update counter. Unlike
    /// `mvcc_epoch`, this must never be used to skip a storage observation.
    fn memory_contract_metadata_id(&self) -> Option<usize> {
        None
    }

    /// Get the underlying store
    fn store(&self) -> Arc<dyn Store>;

    /// Returns the underlying store's monotonic state generation without
    /// requiring callers to clone an `Arc<dyn Store>`.
    fn state_generation(&self) -> u64 {
        self.store().state_generation()
    }

    /// Visits every committed logical key and decoded value in bytewise key order
    /// for an offline export. Missing cold records, read errors and visitor errors
    /// abort the scan. Discard any output if this returns an error.
    ///
    /// Use a fresh, pinned snapshot with no pending writes. Keep writes and
    /// pruning stopped throughout the export. The visitor must not re-enter the
    /// store or snapshot, which may hold read locks during the callback.
    fn try_visit_logical_entries(
        &self,
        _visit: &mut dyn FnMut(&[u8], &[u8]) -> StorageResult<()>,
    ) -> StorageResult<()> {
        Err(StorageError::invalid_operation(
            "snapshot backend does not support a complete logical export",
        ))
    }

    /// Scans at most `limit` raw entries inside `key_prefix`, starting strictly
    /// after (forward) or before (backward) `start`.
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
        let prefix_owned = key_prefix.map(<[u8]>::to_vec);
        let mut entries = Vec::with_capacity(limit.min(64));
        for (key, value) in self.find(prefix_owned.as_ref(), direction) {
            if let Some(prefix) = key_prefix
                && !key.starts_with(prefix)
            {
                break;
            }
            if let Some(cursor) = start {
                let inside = match direction {
                    SeekDirection::Forward => key.as_slice() > cursor,
                    SeekDirection::Backward => key.as_slice() < cursor,
                };
                if !inside {
                    continue;
                }
            }
            entries.push((key, value));
            if entries.len() == limit {
                break;
            }
        }
        entries
    }

    /// Scans at most `limit` decoded `(StorageKey, StorageItem)` entries inside
    /// `key_prefix`, starting strictly after (forward) or before (backward) `start`.
    ///
    /// Backends that can decode directly from borrowed storage slices override this
    /// to avoid allocating intermediate raw `(Vec<u8>, Vec<u8>)` key buffers.
    fn seek_limited_storage_keys(
        &self,
        key_prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Option<Vec<(StorageKey, StorageItem)>> {
        let _ = (key_prefix, start, direction, limit);
        None
    }

    /// Scan one bounded reverse page, strictly before `before`, returning only
    /// matching rows. The limit counts scanned rows, including rejected keys.
    /// On a full page the cursor advances to its last raw key. Continue even
    /// when the selected rows are empty. The return value is (selected rows, full). `keep` must be pure, deterministic
    /// and non-reentrant. Backends may evaluate it under a lock or repeatedly.
    fn seek_filtered_backward_bytes(
        &self,
        prefix: &[u8],
        before: &mut Vec<u8>,
        limit: usize,
        keep: &dyn Fn(&[u8]) -> bool,
    ) -> (RawScanRows, bool) {
        let rows =
            self.seek_limited_bytes(Some(prefix), Some(before), SeekDirection::Backward, limit);
        finish_filtered_page(rows, before, limit, keep)
    }

    /// Scans all plain contract storage entries in ascending serialized key order,
    /// excluding `LedgerContract` (`-4`) and `StateService` (`i32::MIN`).
    ///
    /// Multi-table backends (e.g. `MDBX` v2) override this to scan only the hot
    /// `state` table without reading or decompressing cold ledger/MPT tables.
    fn scan_plain_contract_state(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        const LEDGER_ID_LE: [u8; 4] = (-4i32).to_le_bytes();
        const STATE_SERVICE_ID_LE: [u8; 4] = i32::MIN.to_le_bytes();
        self.find(None, SeekDirection::Forward)
            .filter(|(k, _)| {
                k.len() >= 4 && k[..4] != LEDGER_ID_LE && k[..4] != STATE_SERVICE_ID_LE
            })
            .collect()
    }

    /// Releases any MVCC read-view pin held solely by this snapshot once the
    /// owning write transaction is ready to commit and no further reads will
    /// observe this snapshot. Backends without MVCC undo-log pinning keep this
    /// as a no-op.
    fn release_read_pin(&self) {}

    /// Commits all changes in the snapshot to the database.
    ///
    /// DEPRECATED: Use `try_commit()` instead to properly handle errors.
    /// This method exists for backward compatibility and will log errors but not propagate them.
    fn commit(&mut self) {
        if let Err(e) = self.try_commit() {
            tracing::error!(target: "neo::storage", error = %e, "snapshot commit failed");
        }
    }

    /// Commits all changes in the snapshot to the database, returning an error on failure.
    ///
    /// SECURITY: This method should be used instead of `commit()` to ensure storage errors
    /// are properly handled and not silently ignored, which could lead to data loss or
    /// blockchain state inconsistency.
    fn try_commit(&mut self) -> SnapshotCommitResult;

    /// Attaches an observation-only profiler for backend commit internals.
    /// Backends without internal profiling support may keep this as a no-op.
    fn set_commit_profiler(&mut self, _profiler: Option<Arc<dyn StoreCommitProfiler>>) {}

    /// Returns how long a pinned backend read transaction (e.g., MDBX MVCC RO txn)
    /// has been held, or `None` when not applicable or already released.
    fn ro_txn_age(&self) -> Option<std::time::Duration> {
        None
    }

    /// Releases a pinned backend read transaction if it has been held for at
    /// least `max_age`, preventing slow RPC snapshots from causing freelist bloat.
    /// Returns `true` if a pinned transaction was released.
    fn release_read_pin_if_older_than(&self, _max_age: std::time::Duration) -> bool {
        false
    }

    /// Ensures the backing snapshot holds a reusable read transaction for the
    /// upcoming read sequence, returning an error instead of panicking when
    /// reader slots are exhausted after an earlier pin release.
    fn try_prepare_read(&self) -> StorageResult<()> {
        Ok(())
    }

    /// Commits with synchronous durability and WAL enabled.
    ///
    /// Backends must override this method explicitly; falling back to a normal
    /// commit would make consensus persistence configuration unsafe.
    fn try_commit_durable(&mut self) -> SnapshotCommitResult {
        Err(StorageError::InvalidOperation {
            message: "snapshot backend does not support durable commits".to_string(),
        })
    }
}

pub(crate) fn finish_filtered_page(
    mut rows: RawScanRows,
    before: &mut Vec<u8>,
    limit: usize,
    keep: &dyn Fn(&[u8]) -> bool,
) -> (RawScanRows, bool) {
    let full = limit != 0 && rows.len() == limit;
    if full {
        before.clone_from(&rows[limit - 1].0);
    }
    rows.retain(|(key, _)| keep(key));
    (rows, full)
}

impl dyn StoreSnapshot + '_ {
    /// Ergonomic zero-copy wrapper around [`StoreSnapshot::with_raw_value_bytes`].
    ///
    /// `f` must not re-enter this snapshot for writes.
    #[inline]
    pub fn with_raw_value<R>(&self, key: &[u8], f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let mut f = Some(f);
        let mut out = None;
        self.with_raw_value_bytes(key, &mut |bytes| {
            if let Some(cb) = f.take() {
                out = Some(cb(bytes));
            }
        });
        out
    }
}

/// Runs `write` on the snapshot in `snapshot`, provided no other owner still
/// shares it; otherwise a failure of `what` (`"application logs write"`) is
/// returned.
pub fn with_exclusive_snapshot<T>(
    snapshot: &mut Arc<dyn StoreSnapshot>,
    what: &str,
    write: impl FnOnce(&mut dyn StoreSnapshot) -> Result<T, String>,
) -> Result<T, String> {
    let snapshot =
        Arc::get_mut(snapshot).ok_or_else(|| format!("{what} failed: snapshot is still shared"))?;
    write(snapshot)
}

/// Commits the changes of `snapshot`. A shared snapshot or a failed commit is
/// reported as a failure of `what` (`"snapshot commit"`).
pub fn commit_snapshot(snapshot: &mut Arc<dyn StoreSnapshot>, what: &str) -> Result<(), String> {
    with_exclusive_snapshot(snapshot, what, |snapshot| {
        snapshot
            .try_commit()
            .map_err(|err| format!("{what} failed: {err}"))
    })
}

/// Clears an offline store in bounded pages, optionally retaining a recovery
/// marker. Callers must have stopped writers. On any error the operation may
/// be retried from the beginning with the same marker.
pub fn clear_store_for_recovery(store: &dyn Store, marker: Option<&[u8]>) -> Result<(), String> {
    const PAGE: usize = 4096;
    let mut deleted_through: Option<Vec<u8>> = None;
    loop {
        let mut view = store
            .try_snapshot()
            .map_err(|e| format!("open recovery view: {e}"))?;
        let mut rows = view.seek_limited_bytes(None, None, SeekDirection::Forward, PAGE);
        rows.retain(|(key, _)| Some(key.as_slice()) != marker);
        let Some((first, _)) = rows.first() else {
            break;
        };
        if deleted_through.as_ref().is_some_and(|end| first <= end) {
            return Err("recovery scan encountered a previously deleted range".into());
        }
        deleted_through = rows.last().map(|(key, _)| key.clone());
        with_exclusive_snapshot(&mut view, "clear store", |snapshot| {
            for (key, _) in rows {
                snapshot
                    .delete(key)
                    .map_err(|e| format!("delete recovery key: {e}"))?;
            }
            snapshot
                .try_commit()
                .map_err(|e| format!("commit recovery page: {e}"))
        })?;
    }
    match store.try_flush_durable() {
        Ok(()) | Err(StorageError::InvalidOperation { .. }) => Ok(()),
        Err(err) => Err(format!("flush cleared store: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::providers::MemoryStore;

    fn check_recovery_pages(store: &dyn Store) {
        let marker = StorageKey::create(i32::MIN, 0xf0).to_array();
        let mut view = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut view).unwrap();
        writer.put(marker.clone(), vec![1]).unwrap();
        writer.put(vec![1], vec![2]).unwrap();
        for i in 0..9000u32 {
            let key = StorageKey::from_slice(-4, &i.to_be_bytes()).to_array();
            writer.put(key, vec![3]).unwrap();
        }
        writer.try_commit().unwrap();
        drop(view);
        for _ in 0..2 {
            clear_store_for_recovery(store, Some(&marker)).unwrap();
            assert_eq!(
                store
                    .snapshot()
                    .seek_limited_bytes(None, None, SeekDirection::Forward, 2),
                vec![(marker.clone(), vec![1])]
            );
        }
        clear_store_for_recovery(store, None).unwrap();
        assert!(
            store
                .snapshot()
                .find(None, SeekDirection::Forward)
                .next()
                .is_none()
        );
    }

    #[test]
    fn memory_recovery_preserves_marker_across_pages_and_retries() {
        check_recovery_pages(&MemoryStore::new());
    }

    #[cfg(feature = "mdbx")]
    #[test]
    fn mdbx_recovery_preserves_marker_across_pages_and_retries() {
        use crate::persistence::providers::{MdbxConfig, MdbxStoreProvider};
        let dir = tempfile::tempdir().unwrap();
        let mut config = MdbxConfig::default().with_max_map_size(128 * 1024 * 1024);
        config.storage.path = dir.path().to_path_buf();
        let store = MdbxStoreProvider::new(config).open_mdbx_store("").unwrap();
        check_recovery_pages(store.as_ref());
    }

    fn check_filtered_pages(store: &dyn Store) {
        let mut write = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut write).unwrap();
        // Short and long keys can reside in different physical tables.
        for i in 0..=12u8 {
            writer.put(vec![7, i, 0, 1], vec![i; 1024]).unwrap();
        }
        writer.put(vec![7, 10], vec![]).unwrap();
        writer.put(vec![8], vec![1]).unwrap();
        writer.try_commit().unwrap();
        drop(write);

        let check = |snapshot: &dyn StoreSnapshot| {
            for limit in [0, 1, 4, 7, 14, 15] {
                for select in [0, 1, 2] {
                    let keep = |key: &[u8]| match select {
                        0 => false,
                        1 => true,
                        _ => key[1] <= 3 || key.len() == 2,
                    };
                    let mut before = vec![7, 255];
                    loop {
                        let mut expected = snapshot.seek_limited_bytes(
                            Some(&[7]),
                            Some(&before),
                            SeekDirection::Backward,
                            limit,
                        );
                        let full = limit != 0 && expected.len() == limit;
                        let (rows, more) =
                            snapshot.seek_filtered_backward_bytes(&[7], &mut before, limit, &keep);
                        assert_eq!(more, full);
                        if full {
                            assert_eq!(before, expected.last().unwrap().0);
                        }
                        expected.retain(|(k, _)| keep(k));
                        assert_eq!(rows, expected);
                        if !more {
                            break;
                        }
                    }
                }
            }
        };
        let mut view = store.try_snapshot().unwrap();
        check(&*view);
        let mut write = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut write).unwrap();
        writer.delete(vec![7, 10]).unwrap();
        writer.put(vec![7, 2, 0, 1], vec![3]).unwrap();
        writer.put(vec![7, 14], vec![4]).unwrap();
        check(writer);
        writer.try_commit().unwrap();
        drop(write);
        check(&*view);
        Arc::get_mut(&mut view)
            .unwrap()
            .put(vec![7, 2, 0, 1], vec![9])
            .unwrap();
        check(&*view);
        check(&*store.try_snapshot().unwrap());
    }

    #[test]
    fn memory_filtered_pages_match_raw_cursors() {
        check_filtered_pages(&MemoryStore::new());
    }

    #[cfg(feature = "mdbx")]
    #[test]
    fn mdbx_filtered_pages_match_raw_cursors() {
        use crate::persistence::providers::{MdbxConfig, MdbxStoreProvider};
        let dir = tempfile::tempdir().unwrap();
        let mut config = MdbxConfig::default().with_max_map_size(128 * 1024 * 1024);
        config.storage.path = dir.path().to_path_buf();
        let store = MdbxStoreProvider::new(config).open_mdbx_store("").unwrap();
        check_filtered_pages(store.as_ref());
    }

    fn check_logical_export(store: &dyn Store) {
        let collect = |view: &dyn StoreSnapshot| {
            let mut entries = Vec::new();
            view.try_visit_logical_entries(&mut |key, value| {
                entries.push((key.to_vec(), value.to_vec()));
                Ok(())
            })
            .unwrap();
            entries
        };
        let mut input = vec![
            (b"R".to_vec(), vec![]),
            (b"S".to_vec(), vec![8]),
            (StorageKey::create(i32::MIN, 0xf0).to_array(), vec![1]),
            (StorageKey::create(-4, 5).to_array(), vec![2; 4096]),
        ];
        for height in (0..132u32).chain([255, 256, 65_535, 65_536, u32::MAX]) {
            let suffix = height.to_be_bytes();
            input.push(([&b"S"[..], &suffix].concat(), suffix.to_vec()));
            let mut key = StorageKey::create(-4, 9).to_array();
            key.extend_from_slice(&suffix);
            input.push((key.clone(), vec![3; 32]));
            // A longer key with the same prefix lives in the regular ledger table.
            key.push(1);
            input.push((key, vec![4]));
        }
        let mut batch = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut batch).unwrap();
        assert!(collect(writer).is_empty());
        for (key, value) in &input {
            writer.put(key.clone(), value.clone()).unwrap();
        }
        assert!(
            writer
                .try_visit_logical_entries(&mut |_, _| panic!("dirty snapshot"))
                .is_err()
        );
        writer.try_commit().unwrap();
        drop(batch);

        input.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let view = store.try_snapshot().unwrap();
        assert_eq!(collect(view.as_ref()), input);
        let mut count = 0;
        let err = view.try_visit_logical_entries(&mut |_, _| {
            count += 1;
            if count == 3 {
                return Err(StorageError::io("export interrupted"));
            }
            Ok(())
        });
        assert_eq!(err, Err(StorageError::io("export interrupted")));
        assert_eq!(count, 3);

        let mut batch = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut batch).unwrap();
        writer.delete(b"R".to_vec()).unwrap();
        writer.put(b"S".to_vec(), vec![9]).unwrap();
        writer.try_commit().unwrap();
        drop(batch);
        assert_eq!(collect(view.as_ref()), input);
        assert_ne!(collect(store.try_snapshot().unwrap().as_ref()), input);
        view.release_read_pin();
        assert!(
            view.try_visit_logical_entries(&mut |_, _| panic!("released snapshot"))
                .is_err()
        );
    }

    #[test]
    fn memory_logical_export_is_ordered_pinned_and_fallible() {
        check_logical_export(&MemoryStore::new());
    }

    #[cfg(feature = "mdbx")]
    #[test]
    fn mdbx_logical_export_is_ordered_pinned_and_fallible() {
        use crate::persistence::providers::{MdbxConfig, MdbxStoreProvider};
        let dir = tempfile::tempdir().unwrap();
        let mut config = MdbxConfig::default().with_max_map_size(128 * 1024 * 1024);
        config.storage.path = dir.path().to_path_buf();
        let store = MdbxStoreProvider::new(config).open_mdbx_store("").unwrap();
        check_logical_export(store.as_ref());
    }

    fn check_presence(store: &dyn Store) {
        let key = [0x01; 33];
        let absent = store.try_snapshot().unwrap();
        assert!(!absent.has_record_bytes(&key));

        let mut batch = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut batch).unwrap();
        writer.put(key.to_vec(), vec![0xab; 4096]).unwrap();
        assert!(writer.has_record_bytes(&key));
        writer.try_commit().unwrap();
        drop(batch);
        assert!(!absent.has_record_bytes(&key));

        let present = store.try_snapshot().unwrap();
        assert!(present.has_record_bytes(&key));
        let mut batch = store.try_snapshot().unwrap();
        let writer = Arc::get_mut(&mut batch).unwrap();
        writer.delete(key.to_vec()).unwrap();
        assert!(!writer.has_record_bytes(&key));
        assert!(present.has_record_bytes(&key));
        writer.try_commit().unwrap();
        drop(batch);
        assert!(present.has_record_bytes(&key));
        assert!(!store.try_snapshot().unwrap().has_record_bytes(&key));
    }

    #[test]
    fn memory_presence_tracks_pending_values_and_snapshot_isolation() {
        check_presence(&MemoryStore::new());
    }

    #[cfg(feature = "mdbx")]
    #[test]
    fn mdbx_presence_tracks_pending_values_and_snapshot_isolation() {
        use crate::persistence::providers::{MdbxConfig, MdbxStoreProvider};
        let dir = tempfile::tempdir().unwrap();
        let mut config = MdbxConfig::default().with_max_map_size(128 * 1024 * 1024);
        config.storage.path = dir.path().to_path_buf();
        let store = MdbxStoreProvider::new(config).open_mdbx_store("").unwrap();
        check_presence(store.as_ref());
    }
}
