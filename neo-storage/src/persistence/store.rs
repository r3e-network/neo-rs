use super::{
    commit_profile::StoreCommitProfiler, read_only_store::ReadOnlyStore,
    store_snapshot::StoreSnapshot, write_store::WriteStore,
};
use crate::types::StorageKey;
use parking_lot::RwLock;
use std::any::Any;
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// Delegate for OnNewSnapshot event
pub type OnNewSnapshotDelegate = Box<dyn Fn(&dyn Store, Arc<dyn StoreSnapshot>) + Send + Sync>;

/// Snapshot-notification registry shared by the store backends: a handler
/// list plus the fan-out loop every [`Store`] implementation needs.
///
/// Backend clones deliberately start with an empty registry, matching the
/// previous per-store behavior.
#[derive(Default)]
pub(crate) struct SnapshotHandlers(OnceLock<RwLock<Vec<Arc<OnNewSnapshotDelegate>>>>);

impl SnapshotHandlers {
    /// Registers a handler invoked on every newly created snapshot.
    pub(crate) fn register(&self, handler: OnNewSnapshotDelegate) {
        self.0
            .get_or_init(|| RwLock::new(Vec::new()))
            .write()
            .push(Arc::new(handler));
    }

    /// Invokes every registered handler with the freshly created snapshot.
    /// Handlers are cloned out of the lock so callbacks never trigger `RwLock` deadlock.
    pub(crate) fn trigger(&self, store: &dyn Store, snapshot: Arc<dyn StoreSnapshot>) {
        let Some(handlers) = self.0.get() else {
            return;
        };
        let snapshot_handlers: Vec<Arc<OnNewSnapshotDelegate>> = handlers.read().clone();
        for handler in &snapshot_handlers {
            handler(store, Arc::clone(&snapshot));
        }
    }
}

/// Snapshot of write batch statistics.
///
/// `Default` is the zero snapshot a caller uses when no write buffer is running.
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteBatchStatsSnapshot {
    /// Total number of batches flushed so far.
    pub batches_flushed: u64,
    /// Total number of operations written across all flushes.
    pub operations_written: u64,
    /// Total bytes written across all flushes.
    pub bytes_written: u64,
    /// Cumulative flush duration in milliseconds.
    pub total_flush_duration_ms: u64,
    /// Number of flushes triggered by the delay timeout.
    pub flush_timeouts: u64,
    /// Operations currently buffered and not yet flushed.
    pub pending_operations: usize,
    /// Payload bytes currently buffered and not yet flushed.
    pub pending_bytes: usize,
}

impl WriteBatchStatsSnapshot {
    /// Calculates average flush duration in milliseconds.
    pub fn avg_flush_duration_ms(&self) -> f64 {
        if self.batches_flushed == 0 {
            0.0
        } else {
            self.total_flush_duration_ms as f64 / self.batches_flushed as f64
        }
    }

    /// Calculates average bytes per flush.
    pub fn avg_bytes_per_flush(&self) -> f64 {
        if self.batches_flushed == 0 {
            0.0
        } else {
            self.bytes_written as f64 / self.batches_flushed as f64
        }
    }

    /// Calculates average operations per flush.
    pub fn avg_ops_per_flush(&self) -> f64 {
        if self.batches_flushed == 0 {
            0.0
        } else {
            self.operations_written as f64 / self.batches_flushed as f64
        }
    }
}

/// Observation-only snapshot of the acceleration structures a store owns.
///
/// A backend reports only the components it actually runs. `None` means the
/// backend has no such component, which callers must distinguish from a
/// component that is present but idle.
#[derive(Debug, Clone, Default)]
pub struct StoreAccelerationStats {
    /// Write-batch buffer counters, when this backend buffers writes.
    pub write_buffer: Option<WriteBatchStatsSnapshot>,
}

/// Observation-only counters for one backend cache (block or row).
///
/// Every value is a byte count sampled at call time; nothing here influences
/// caching behaviour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheUsageStats {
    /// Configured capacity in bytes.
    pub capacity: usize,
    /// Bytes currently held by the cache.
    pub usage: usize,
    /// Bytes held by entries that may not be evicted (index/filter pinning).
    pub pinned_usage: usize,
}

/// Runtime environment geometry and reader-slot telemetry for `MDBX` stores.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MdbxEnvStats {
    /// Current mapped/allocated database size in bytes.
    pub map_used_bytes: u64,
    /// Configured maximum virtual map ceiling in bytes.
    pub map_max_bytes: u64,
    /// Reader slot high-water mark reported by MDBX (`mi_numreaders`).
    pub readers_used: u32,
    /// Effective environment limit (`mi_maxreaders`), which may exceed the requested value.
    pub readers_max: u32,
}

/// Observation-only snapshot of the storage-engine caches behind a store.
///
/// Sizes are reported separately from usage so an operator can tell a cold but
/// correctly sized cache from a small one that is thrashing. Optional fields
/// mean the backend could not answer the question, which callers must not read
/// as zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreCacheStats {
    /// Block cache capacity, usage and pinned usage.
    pub block_cache: CacheUsageStats,
    /// Row cache counters, `None` when the backend runs without a row cache.
    pub row_cache: Option<CacheUsageStats>,
    /// Bytes of SST index blocks, when the backend reports them.
    pub index_size: Option<usize>,
    /// Bytes of SST filter blocks, when the backend reports them.
    pub filter_size: Option<usize>,
    /// Bytes of SST data blocks, when the backend reports them.
    pub data_block_size: Option<usize>,
    /// Backend estimate of memory held by table readers (index + filter blocks
    /// not served from the block cache).
    pub estimate_table_readers_mem: Option<usize>,
}

/// One group of entries of a store, as measured by [`Store::key_space_sizes`].
///
/// `prefix` is the leading key bytes every entry of the group shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreKeySpace {
    /// Leading key bytes the group was formed by.
    pub prefix: Vec<u8>,
    /// Live entries in the group.
    pub entries: u64,
    /// Sum of key and value lengths of those entries, in bytes.
    pub bytes: u64,
}

/// Sizes of a store's live entries, grouped by leading key bytes.
///
/// `bytes` counts key and value lengths as the node wrote them. It is not the
/// size on disk: compression, indexes and overwritten entries that compaction
/// has not dropped yet all make the two differ.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreKeySpaceReport {
    /// Live entries in the whole store.
    pub entries: u64,
    /// Sum of key and value lengths over the whole store.
    pub bytes: u64,
    /// Groups, largest first. Equal sizes stay in key order.
    pub groups: Vec<StoreKeySpace>,
}

/// Point-in-time read-only view over raw store bytes held for the duration of a
/// single [`Store::with_consistent_raw_reader`] callback (e.g., an in-memory
/// `RwLockReadGuard` avoiding MVCC snapshot registration write locks).
pub trait ConsistentRawReader: Sync {
    /// Passes the raw value bytes for `key` directly to `visitor` without allocation.
    fn with_raw_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool;

    /// Returns a monotonic view identity `(store_instance_id, version)` when available.
    fn view_id(&self) -> Option<(usize, u64)> {
        None
    }
}

/// This interface provides methods for reading, writing from/to database.
/// Developers should implement this interface to provide new storage engines for NEO.
pub trait Store: ReadOnlyStore + WriteStore<Vec<u8>, Vec<u8>> + Send + Sync + Any {
    /// Existing data file of this store, for local recovery identity checks.
    /// A store without a stable file can only be identified within this process.
    fn database_file(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// Creates a snapshot of the database.
    fn snapshot(&self) -> Arc<dyn StoreSnapshot>;

    /// Fallible counterpart of [`Self::snapshot`] so callers outside consensus
    /// execution (RPC, backup, diagnostics) can surface backend failures such as
    /// exhausted MDBX reader slots instead of panicking.
    fn try_snapshot(&self) -> crate::error::StorageResult<Arc<dyn StoreSnapshot>> {
        Ok(self.snapshot())
    }

    /// Runs `f` against a point-in-time consistent raw key/value reader without
    /// allocating an `Arc<dyn StoreSnapshot>` or mutating MVCC registration tables.
    ///
    /// Returns `true` if the backend supports this fast path and invoked `f`, or
    /// `false` if the caller should fall back to [`Self::try_snapshot`].
    fn with_consistent_raw_reader(&self, _f: &mut dyn FnMut(&dyn ConsistentRawReader)) -> bool {
        false
    }

    /// Passes the raw value bytes for `key` directly to `visitor` without
    /// allocating an owned `Vec<u8>` when the backend supports borrowed reads
    /// (such as MDBX mmap pages, RocksDB pinned slices, or in-memory maps).
    ///
    /// Returns `true` when the key exists and `visitor` was invoked.
    /// `visitor` must not re-enter this store (neither reads nor writes), as
    /// backends may hold non-reentrant transaction or lock guards across the callback.
    fn with_raw_value_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        let storage_key = StorageKey::from_bytes(key);
        if let Some(item) = self.try_get(&storage_key) {
            visitor(item.value_bytes().as_ref());
            true
        } else {
            false
        }
    }

    /// Returns `true` when this store serves reads directly from memory-mapped
    /// OS pages (such as `MdbxStore`).
    fn is_memory_mapped(&self) -> bool {
        false
    }

    /// Event raised when a new snapshot is created
    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate);

    /// Enables storage-level fast-sync optimizations when supported.
    fn enable_fast_sync_mode(&self) {}

    /// Disables storage-level fast-sync optimizations.
    fn disable_fast_sync_mode(&self) {}

    /// Switches the store to catch-up mode when supported: the batching of
    /// fast sync without fsync, keeping writes that survive a process crash.
    fn enable_catch_up_mode(&self) {}

    /// Leaves catch-up mode when supported, back to the batch configuration the
    /// store was opened with.
    fn disable_catch_up_mode(&self) {}

    /// Flushes pending writes to durable storage when supported.
    fn flush(&self) {}

    /// Forces all writes already accepted by the backend to durable storage.
    /// Unlike legacy `flush`, failures are returned so callers can fail closed.
    fn try_flush_durable(&self) -> crate::error::StorageResult<()> {
        Err(crate::error::StorageError::InvalidOperation {
            message: "store backend does not support explicit durable flushes".to_string(),
        })
    }

    /// Writes a consistent copy of the whole store to `path`.
    ///
    /// The backend that owns the data takes the copy, so it is valid while the
    /// node keeps writing. `path` must not exist yet and belongs to the caller
    /// once the call returns `Ok`; on `Err` it may hold a partial copy.
    fn checkpoint(&self, path: &Path) -> crate::error::StorageResult<()> {
        let _ = path;
        Err(crate::error::StorageError::InvalidOperation {
            message: "store backend does not support checkpoints".to_string(),
        })
    }

    /// Measures the store's live entries, grouped by their first `prefix_len`
    /// key bytes. A key shorter than that forms a group of its own full key.
    ///
    /// This reads the whole store once, so it takes as long as the backend
    /// needs to stream every entry. Callers run it only on an operator's
    /// request and off the node's hot paths. A backend that cannot iterate its
    /// key space refuses with `InvalidOperation`.
    fn key_space_sizes(
        &self,
        prefix_len: usize,
    ) -> crate::error::StorageResult<StoreKeySpaceReport> {
        let _ = prefix_len;
        Err(crate::error::StorageError::InvalidOperation {
            message: "store backend does not report its key space".to_string(),
        })
    }

    /// Returns whether snapshots can force WAL-backed synchronous durability.
    fn supports_durable_writes(&self) -> bool {
        false
    }

    /// Returns a monotonic version of the store's committed contents.
    ///
    /// Caches fronting a mutable store use it to detect commits performed by
    /// other writers and to drop values those commits superseded. Backends that
    /// cannot report a version fall back to `0`, which disables that check.
    fn state_generation(&self) -> u64 {
        0
    }

    /// Returns `(pruned_floor, active_segment_id)` for backends with cold segment
    /// files (e.g. `MDBX` + `StaticFileStore`). Defaults to `None`.
    fn cold_segment_watermark(&self) -> Option<(u32, u32)> {
        None
    }

    /// Records the inclusive maximum block height contained in cold segment
    /// `segment_id`. Backends without cold segments treat this as a no-op.
    fn record_cold_segment_max_height(
        &self,
        _segment_id: u32,
        _max_height: u32,
    ) -> crate::error::StorageResult<()> {
        Ok(())
    }

    /// Safely prunes cold historical segments strictly older than `keep_from_height`.
    ///
    /// Backends that do not guarantee cold segments contain only immutable Ledger
    /// history return `InvalidOperation` rather than risking orphaned state pointers.
    fn prune_cold_ledger_segments_before_height(
        &self,
        _keep_from_height: u32,
    ) -> crate::error::StorageResult<(usize, u64)> {
        Err(crate::error::StorageError::InvalidOperation {
            message: "height-gated cold segment pruning requires an MDBX ColdLedgerOnly store"
                .to_string(),
        })
    }

    /// Commits tracked `(key, value)` entries directly to the backend without
    /// opening a point-in-time snapshot. Returns `None` when the backend uses
    /// the standard snapshot commit path.
    fn commit_tracked_entries(
        &self,
        _entries: &mut [(&StorageKey, Option<&[u8]>)],
        _profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        None
    }

    /// Returns `true` when this store keeps all data in RAM (e.g. `MemoryStore`),
    /// allowing short-lived read caches to skip redundant LRU/bloom layers.
    fn is_in_memory(&self) -> bool {
        false
    }

    /// Returns `true` when [`Self::commit_tracked_and_raw_entries`] handles commits
    /// directly without falling back to a snapshot-based commit.
    fn supports_direct_commit(&self) -> bool {
        false
    }

    /// Returns `true` when [`Self::commit_tracked_and_owned_raw_entries`] can move
    /// owned raw puts into the backend instead of cloning borrowed ones.
    fn supports_owned_raw_commit(&self) -> bool {
        false
    }

    /// Commits tracked `(key, value)` entries together with unsorted raw puts
    /// atomically without opening a point-in-time snapshot. Returns `None` when
    /// the backend falls back to the standard snapshot commit path.
    fn commit_tracked_and_raw_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        if raw_puts.is_empty() {
            self.commit_tracked_entries(entries, profiler)
        } else {
            None
        }
    }

    /// Commits tracked `(key, value)` entries together with a flat borrowed
    /// [`RawWriteArena`](super::data_cache::RawWriteArena), owned raw puts, and
    /// singleton raw puts without cloning intermediate `Vec<u8>` pairs.
    fn commit_tracked_and_raw_arena(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &super::data_cache::RawWriteArena,
        owned_puts: &[(Vec<u8>, Vec<u8>)],
        singletons: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        if raw_puts.is_empty() && singletons.is_empty() {
            return self.commit_tracked_and_raw_entries(entries, owned_puts, profiler);
        }
        if raw_puts.is_empty() && owned_puts.is_empty() {
            return self.commit_tracked_and_raw_entries(entries, singletons, profiler);
        }
        let mut owned = raw_puts.to_owned_pairs();
        owned.extend_from_slice(owned_puts);
        owned.extend_from_slice(singletons);
        self.commit_tracked_and_raw_entries(entries, &owned, profiler)
    }

    /// Owned variant of [`Self::commit_tracked_and_raw_entries`] used when the
    /// caller exclusively owns the staged raw puts and can hand them over.
    fn commit_tracked_and_owned_raw_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: Vec<(Vec<u8>, Vec<u8>)>,
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        self.commit_tracked_and_raw_entries(entries, &raw_puts, profiler)
    }

    /// Returns `true` when [`Self::commit_raw_arena_and_deletes`] is implemented
    /// for atomic zero-copy commits of a [`RawWriteArena`](super::data_cache::RawWriteArena)
    /// plus raw key deletions (deletes applied before puts, last-write-wins).
    fn supports_raw_arena_commit(&self) -> bool {
        false
    }

    /// Atomically commits `deletes` followed by `puts` directly from a contiguous
    /// [`RawWriteArena`](super::data_cache::RawWriteArena) without allocating
    /// per-entry `Vec<u8>` wrappers. Safe for both in-memory and fallible disk backends.
    fn commit_raw_arena_and_deletes(
        &self,
        _puts: &super::data_cache::RawWriteArena,
        _deletes: &[Vec<u8>],
        _profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        None
    }

    /// Returns `true` when [`Self::commit_owned_entry_changes`] can take
    /// ownership of drained modified entries and complete the commit without
    /// fail. Only enabled for backends whose direct commit is infallible.
    fn supports_owned_entry_commit(&self) -> bool {
        false
    }

    /// Commits owned modified dictionary entries together with owned raw puts.
    /// Returns `None` when the backend does not implement this path. The caller
    /// drains its staged cache before invoking this and drops it unconditionally,
    /// so implementations must only return `Some` when the write cannot fail.
    fn commit_owned_entry_changes(
        &self,
        _entries: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        _raw_puts: Vec<(Vec<u8>, Vec<u8>)>,
        _profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        None
    }

    /// Downcast support for concrete implementations.
    fn as_any(&self) -> &dyn Any;

    /// Returns acceleration telemetry for the caching structures this backend
    /// actually runs.
    ///
    /// The default reports nothing: a backend without a read cache or a write
    /// buffer must not fabricate counters. Implementations return a snapshot
    /// only; the store's behaviour never depends on who reads it.
    fn acceleration_stats(&self) -> Option<StoreAccelerationStats> {
        None
    }

    /// Returns runtime `MDBX` geometry and reader-slot telemetry when supported.
    fn mdbx_stats(&self) -> Option<MdbxEnvStats> {
        None
    }

    /// Returns the storage-engine cache counters behind this store, if the
    /// backend has any.
    ///
    /// The default reports nothing: a backend without block or row caches must
    /// not fabricate counters. Reading this never changes cache contents.
    fn cache_stats(&self) -> Option<StoreCacheStats> {
        None
    }
}

impl dyn Store + '_ {
    /// Ergonomic zero-copy wrapper around [`Store::with_raw_value_bytes`].
    ///
    /// `f` must not re-enter this store for writes.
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
