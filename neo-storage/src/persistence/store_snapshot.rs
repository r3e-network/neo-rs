use super::{
    commit_profile::StoreCommitProfiler, read_only_store::ReadOnlyStoreGeneric, store::Store,
    write_store::WriteStore,
};
use crate::error::StorageError;
use crate::types::SeekDirection;
use std::sync::Arc;

/// Result type for snapshot commit operations.
pub type SnapshotCommitResult = Result<(), StorageError>;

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

    /// Reads a batch of raw serialized keys in caller order, returning `None` for
    /// missing keys.
    fn try_multi_get_bytes(&self, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
        keys.iter().map(|key| self.try_get_bytes(key)).collect()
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

    /// Get the underlying store
    fn store(&self) -> Arc<dyn Store>;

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
