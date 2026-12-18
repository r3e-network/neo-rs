use crate::persistence::data_cache::trackable::FastStorageHashBuilder;
use crate::persistence::read_cache::raw_storage_key_namespace_bit;
use crate::{
    error::{StorageError, StorageResult},
    persistence::{
        commit_profile::{StoreCommitProfiler, StoreCommitStage, StoreCommitTimer},
        read_cache::{ReadCacheConfig, StorageReadCache},
        read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
        seek_direction::SeekDirection,
        storage::StorageConfig,
        store::{
            OnNewSnapshotDelegate, SnapshotHandlers, Store, StoreAccelerationStats,
            StoreCacheStats, StoreKeySpaceReport,
        },
        store_snapshot::StoreSnapshot,
        write_batch_buffer::{WriteBatchConfig, WriteBatchStatsSnapshot},
        write_store::WriteStore,
    },
    types::{StorageItem, StorageKey},
};
use hashbrown::HashMap as FastHashMap;
use parking_lot::{Mutex, RwLock};
use rocksdb::{
    DB, DBIteratorWithThreadMode, ReadOptions, Snapshot as DbSnapshot, WriteBatch, WriteOptions,
};
use std::{
    collections::BTreeMap,
    fs, mem,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tracing::{debug, error, warn};

use super::provider::{self, BatchCommitter, ReadAheadConfig};

mod admin;
mod read_only;
mod snapshot;
#[cfg(test)]
mod tests;

pub use snapshot::RocksDbSnapshot;

const ROCKSDB_WRITE_BATCH_HEADER_LEN: usize = 12;
const ROCKSDB_TYPE_DELETION: u8 = 0x00;
const ROCKSDB_TYPE_VALUE: u8 = 0x01;
const MAX_RETAINED_WIRE_SCRATCH_BYTES: usize = 4 * 1024 * 1024;

thread_local! {
    static WRITE_BATCH_WIRE_SCRATCH: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[inline]
fn with_wire_scratch<R>(capacity: usize, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    WRITE_BATCH_WIRE_SCRATCH.with(|cell| {
        if let Ok(mut wire) = cell.try_borrow_mut() {
            wire.clear();
            if wire.capacity() < capacity {
                wire.reserve(capacity);
            }
            let result = f(&mut wire);
            if wire.capacity() > MAX_RETAINED_WIRE_SCRATCH_BYTES {
                wire.clear();
                wire.shrink_to(MAX_RETAINED_WIRE_SCRATCH_BYTES);
            }
            result
        } else {
            let mut wire = Vec::with_capacity(capacity);
            f(&mut wire)
        }
    })
}

struct SyncWriteOptions(WriteOptions);

// SAFETY: Each `WriteOptions` is configured once at store initialization and passed
// strictly as immutable `&WriteOptions` (`const rocksdb_writeoptions_t*`) into
// thread-safe RocksDB `write_opt` / `put_opt` C FFI calls.
unsafe impl Send for SyncWriteOptions {}
unsafe impl Sync for SyncWriteOptions {}

fn build_cached_write_options() -> Arc<[SyncWriteOptions; 4]> {
    let make = |sync: bool, disable_wal: bool| {
        let mut opts = WriteOptions::default();
        opts.set_sync(sync);
        if disable_wal {
            opts.disable_wal(true);
        }
        SyncWriteOptions(opts)
    };
    Arc::new([
        make(false, false),
        make(true, false),
        make(false, true),
        make(true, true),
    ])
}

#[inline]
fn push_varint32(buf: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        buf.push((value as u8) | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

#[inline]
fn encode_write_batch_put(buf: &mut Vec<u8>, key: &[u8], val: &[u8]) {
    buf.push(ROCKSDB_TYPE_VALUE);
    push_varint32(buf, key.len() as u32);
    buf.extend_from_slice(key);
    push_varint32(buf, val.len() as u32);
    buf.extend_from_slice(val);
}

#[inline]
fn encode_write_batch_delete(buf: &mut Vec<u8>, key: &[u8]) {
    buf.push(ROCKSDB_TYPE_DELETION);
    push_varint32(buf, key.len() as u32);
    buf.extend_from_slice(key);
}

/// Encodes sorted tracked entries plus raw arena/owned/singleton puts directly into
/// RocksDB's wire `WriteBatch` format in one pre-sized buffer, crossing the C FFI
/// boundary once (`WriteBatch::from_data`) instead of once per record.
fn build_write_batch_from_tracked_and_raw(
    entries: &[(&StorageKey, Option<&[u8]>)],
    raw_arena: Option<&crate::persistence::data_cache::RawWriteArena>,
    owned_puts: &[(Vec<u8>, Vec<u8>)],
    singletons: &[(Vec<u8>, Vec<u8>)],
) -> WriteBatch {
    let arena_len = raw_arena.map_or(0, |a| a.len());
    let total_count = entries
        .len()
        .saturating_add(arena_len)
        .saturating_add(owned_puts.len())
        .saturating_add(singletons.len());

    let mut capacity = ROCKSDB_WRITE_BATCH_HEADER_LEN;
    let mut lengths_fit_u32 = u32::try_from(total_count).is_ok();
    if lengths_fit_u32 {
        for (key, value) in entries {
            let klen = key.length();
            let vlen = value.map_or(0, <[u8]>::len);
            if u32::try_from(klen).is_err() || u32::try_from(vlen).is_err() {
                lengths_fit_u32 = false;
                break;
            }
            capacity = capacity
                .saturating_add(klen)
                .saturating_add(vlen)
                .saturating_add(if value.is_some() { 11 } else { 6 });
        }
    }
    if lengths_fit_u32 && let Some(arena) = raw_arena {
        // Check `total_payload_bytes <= u32::MAX` as an O(1) sufficient proof that every
        // individual slice in `arena` fits in `u32`.
        if u32::try_from(arena.total_payload_bytes()).is_ok() {
            capacity = capacity
                .saturating_add(arena.total_payload_bytes())
                .saturating_add(arena.len().saturating_mul(11));
        } else {
            lengths_fit_u32 = false;
        }
    }
    if lengths_fit_u32 {
        for (k, v) in owned_puts.iter().chain(singletons.iter()) {
            if u32::try_from(k.len()).is_err() || u32::try_from(v.len()).is_err() {
                lengths_fit_u32 = false;
                break;
            }
            capacity = capacity
                .saturating_add(k.len())
                .saturating_add(v.len())
                .saturating_add(11);
        }
    }

    if !lengths_fit_u32 {
        let mut batch = WriteBatch::default();
        for (key, value) in entries {
            key.with_serialized_bytes(|raw| match value {
                Some(val) => batch.put(raw, val),
                None => batch.delete(raw),
            });
        }
        if let Some(arena) = raw_arena {
            for (k, v) in arena.iter() {
                batch.put(k, v);
            }
        }
        for (k, v) in owned_puts.iter().chain(singletons.iter()) {
            batch.put(k, v);
        }
        return batch;
    }

    with_wire_scratch(capacity, |wire| {
        wire.extend_from_slice(&0u64.to_le_bytes());
        wire.extend_from_slice(&(total_count as u32).to_le_bytes());
        for (key, value) in entries {
            key.with_serialized_bytes(|raw| match value {
                Some(val) => encode_write_batch_put(wire, raw, val),
                None => encode_write_batch_delete(wire, raw),
            });
        }
        if let Some(arena) = raw_arena {
            for (k, v) in arena.iter() {
                encode_write_batch_put(wire, k, v);
            }
        }
        for (k, v) in owned_puts.iter().chain(singletons.iter()) {
            encode_write_batch_put(wire, k, v);
        }
        WriteBatch::from_data(wire)
    })
}

pub(super) fn build_write_batch_from_ordered_pending(
    ordered: &[(&Vec<u8>, &Option<Vec<u8>>)],
) -> WriteBatch {
    let mut capacity = ROCKSDB_WRITE_BATCH_HEADER_LEN;
    let mut lengths_fit_u32 = u32::try_from(ordered.len()).is_ok();
    if lengths_fit_u32 {
        for (key, value) in ordered {
            let vlen = value.as_deref().map_or(0, <[u8]>::len);
            if u32::try_from(key.len()).is_err() || u32::try_from(vlen).is_err() {
                lengths_fit_u32 = false;
                break;
            }
            capacity = capacity
                .saturating_add(key.len())
                .saturating_add(vlen)
                .saturating_add(if value.is_some() { 11 } else { 6 });
        }
    }
    if !lengths_fit_u32 {
        let mut batch = WriteBatch::default();
        for (key, value) in ordered {
            match value {
                Some(val) => batch.put(key, val),
                None => batch.delete(key),
            }
        }
        return batch;
    }
    with_wire_scratch(capacity, |wire| {
        wire.extend_from_slice(&0u64.to_le_bytes());
        wire.extend_from_slice(&(ordered.len() as u32).to_le_bytes());
        for (key, value) in ordered {
            match value {
                Some(val) => encode_write_batch_put(wire, key, val),
                None => encode_write_batch_delete(wire, key),
            }
        }
        WriteBatch::from_data(wire)
    })
}

/// RocksDB-backed byte store implementing the workspace [`Store`]/[`WriteStore`]
/// traits, with write buffering, an optional point read cache, and
/// crash-safe snapshot commits.
pub struct RocksDbStore {
    pub(crate) db: Arc<DB>,
    pub(crate) snapshot_handlers: SnapshotHandlers,
    pub(crate) batch_committer: Arc<BatchCommitter>,
    pub(crate) batch_config: Arc<RwLock<WriteBatchConfig>>,
    /// The batch configuration the store was opened with. A mode that is
    /// switched off returns to it, not to a preset of its own.
    opening_batch_config: WriteBatchConfig,
    /// Pre-built `(sync, disable_wal)` `WriteOptions` avoiding per-commit FFI allocs.
    write_options: Arc<[SyncWriteOptions; 4]>,
    pub(crate) read_cache: Option<Arc<StorageReadCache>>,
    pub(crate) read_ahead_config: ReadAheadConfig,
    /// Handles to the block and row caches this database runs with, retained
    /// purely so cache statistics can be read back.
    pub(crate) caches: provider::CacheHandles,
    /// Commit version of the database contents. Every write path advances it so
    /// readers can tell whether a value they just read predates a commit.
    cache_generation: Arc<AtomicU64>,
    /// Serializes cache invalidation against cache fills: a fill may only
    /// publish a value whose observed generation is still current.
    cache_gate: Arc<RwLock<()>>,
    /// Monotonic generation incremented on every WAL-disabled write.
    pub(crate) wal_disabled_write_gen: Arc<AtomicU64>,
    /// Highest `wal_disabled_write_gen` known to have reached disk via `flush_opt`.
    pub(crate) flushed_memtable_gen: Arc<AtomicU64>,
}

impl std::fmt::Debug for RocksDbStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RocksDbStore")
            .field("path", &self.db.path())
            .field("opening_batch_config", &self.opening_batch_config)
            .field("has_read_cache", &self.read_cache.is_some())
            .field("read_ahead_config", &self.read_ahead_config)
            .field(
                "cache_generation",
                &self.cache_generation.load(Ordering::Relaxed),
            )
            .field(
                "wal_disabled_write_gen",
                &self.wal_disabled_write_gen.load(Ordering::Relaxed),
            )
            .field(
                "flushed_memtable_gen",
                &self.flushed_memtable_gen.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl RocksDbStore {
    pub(crate) fn open(
        config: &StorageConfig,
        batch_config: WriteBatchConfig,
        read_cache_config: &Option<ReadCacheConfig>,
        enable_bloom_filters: bool,
        enable_read_ahead: bool,
    ) -> Result<Self, rocksdb::Error> {
        if let Some(parent) = config.path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(err) = fs::create_dir_all(parent)
        {
            warn!(
                target: "neo",
                path = %config.path.display(),
                error = %err,
                "failed to create RocksDB data directory"
            );
        }

        let (options, caches) =
            provider::build_db_options_with_caches(config, enable_bloom_filters);
        let db = if config.read_only {
            Arc::new(DB::open_for_read_only(&options, &config.path, false)?)
        } else {
            Arc::new(DB::open(&options, &config.path)?)
        };

        let batch_committer = Arc::new(BatchCommitter::new(Arc::clone(&db), batch_config));

        let read_cache = read_cache_config
            .as_ref()
            .map(|cfg| Arc::new(StorageReadCache::new(*cfg)));

        let read_ahead_config = ReadAheadConfig {
            enabled: enable_read_ahead,
            ..Default::default()
        };

        Ok(Self {
            db,
            snapshot_handlers: SnapshotHandlers::default(),
            batch_committer,
            batch_config: Arc::new(RwLock::new(batch_config)),
            opening_batch_config: batch_config,
            write_options: build_cached_write_options(),
            read_cache,
            read_ahead_config,
            caches,
            cache_generation: Arc::new(AtomicU64::new(0)),
            cache_gate: Arc::new(RwLock::new(())),
            wal_disabled_write_gen: Arc::new(AtomicU64::new(0)),
            flushed_memtable_gen: Arc::new(AtomicU64::new(0)),
        })
    }

    fn iterator_from(
        &self,
        key_or_prefix: &[u8],
        direction: SeekDirection,
    ) -> DBIteratorWithThreadMode<'_, DB> {
        provider::iterator_from(
            self.db.as_ref(),
            None,
            key_or_prefix,
            direction,
            &self.read_ahead_config,
        )
    }

    /// Returns the commit generation that cache fills must match to be published.
    fn read_cache_generation(&self) -> u64 {
        self.cache_generation.load(Ordering::Acquire)
    }

    /// Publishes a value read from the database if no commit raced the read.
    fn fill_read_cache(&self, key: &StorageKey, item: &StorageItem, expected_generation: u64) {
        fill_read_cache_if_current(
            self.read_cache.as_deref(),
            &self.cache_gate,
            &self.cache_generation,
            expected_generation,
            key,
            item,
        );
    }

    /// Advances the commit generation and drops the superseded keys from raw bytes
    /// without constructing temporary `StorageKey`s when no read cache is attached.
    fn invalidate_read_cache_raw<'a>(&self, raw_keys: impl IntoIterator<Item = &'a [u8]>) {
        let _gate = self.cache_gate.write();
        self.cache_generation.fetch_add(1, Ordering::AcqRel);
        if let Some(cache) = &self.read_cache
            && !cache.is_empty()
        {
            let keys: Vec<StorageKey> = raw_keys.into_iter().map(StorageKey::from_bytes).collect();
            cache.remove_batch(keys.iter());
        }
    }

    /// Drops every cached read after a write path that did not report its keys.
    ///
    /// Batched commits write through the batch buffer, which knows nothing about
    /// this store's cache entries. Clearing them wholesale is the only sound
    /// option, and it advances the generation so racing fills are discarded too.
    fn invalidate_all_reads(&self) {
        let _gate = self.cache_gate.write();
        self.cache_generation.fetch_add(1, Ordering::AcqRel);
        if let Some(cache) = &self.read_cache {
            cache.clear();
        }
    }

    /// Creates the same raw snapshot while preserving a caller's callback identity.
    /// Compatibility facades pass themselves; all handlers and snapshot state stay here.
    pub fn snapshot_for(&self, callback_store: &dyn Store) -> Arc<dyn StoreSnapshot> {
        self.snapshot_with_store(callback_store, |store| store)
    }

    /// Wraps only the exposed store handle, not the raw snapshot or commit state.
    /// This keeps compatibility downcasts and callback identity in upper layers.
    pub fn snapshot_with_store<F>(
        &self,
        callback_store: &dyn Store,
        wrap_store: F,
    ) -> Arc<dyn StoreSnapshot>
    where
        F: FnOnce(Arc<RocksDbStore>) -> Arc<dyn Store>,
    {
        let store_arc = Arc::new(self.clone());
        let store_view = wrap_store(Arc::clone(&store_arc));
        let mut snapshot = RocksDbSnapshot::new(
            self.db.clone(),
            store_arc,
            self.read_cache.clone(),
            self.read_ahead_config,
        );
        snapshot.store_view = store_view;
        let snapshot = Arc::new(snapshot);

        self.snapshot_handlers
            .trigger(callback_store, snapshot.clone());

        snapshot
    }
}

/// R09: a RocksDB read error is unrecoverable for a deterministic state
/// machine — interpreting it as "key absent" lets state decisions run on
/// fabricated data. Fail fast instead of returning `None`.
fn fail_fast_read(op: &str, err: &rocksdb::Error) -> ! {
    error!(target: "neo", error = %err, op, "rocksdb read failed; failing fast");
    panic!("RocksDB {op} failed: {err}");
}

/// Reads the byte count that follows `key` in a RocksDB property text blob.
///
/// `rocksdb.aggregated-table-properties` renders the table properties as
/// `# <name>=<value>` pairs, so the parser anchors on the key and then reads the
/// digits after the next `=`. Reading digits straight after the key would be
/// wrong: the index entry is named `index block size (user-key? N, delta-value?
/// N)` and would yield the flag inside the name instead of the size.
fn property_bytes(properties: &str, key: &str) -> Option<usize> {
    let after_key = &properties[properties.find(key)? + key.len()..];
    let value = &after_key[after_key.find('=')? + 1..];
    let digits: String = value
        .chars()
        .skip_while(|ch| ch.is_ascii_whitespace())
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Publishes a read-cache entry only when no invalidation happened since the
/// value was read from the database.
///
/// The generation check and the insertion happen under the read side of the
/// invalidation gate, while [`RocksDbStore::invalidate_read_cache_raw`] advances the
/// generation and clears superseded keys under its write side. A reader that
/// observed an older generation therefore cannot re-insert a pre-commit value
/// after the invalidation ran.
fn fill_read_cache_if_current(
    read_cache: Option<&StorageReadCache>,
    gate: &RwLock<()>,
    generation: &AtomicU64,
    expected_generation: u64,
    key: &StorageKey,
    item: &StorageItem,
) {
    let Some(cache) = read_cache else {
        return;
    };
    let _gate = gate.read();
    if generation.load(Ordering::Acquire) != expected_generation {
        return;
    }
    let size = item.value_bytes().len() + std::mem::size_of::<StorageKey>();
    cache.put(key.clone(), item.clone(), size);
}

/// Owned row scan shared by the store and its snapshots.
///
/// A backward scan with a prefix walks the reverse prefix iterator; every other
/// scan seeks to `key_prefix` (or the start) and stops at the prefix boundary.
/// `read_options` is `None` for latest-state reads and the snapshot's view
/// otherwise; `op` names the scan in fail-fast messages.
fn scan_rows<'a>(
    db: &'a DB,
    read_options: Option<ReadOptions>,
    key_prefix: Option<&[u8]>,
    direction: SeekDirection,
    read_ahead_config: &ReadAheadConfig,
    op: &'static str,
) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + 'a> {
    let owned = |res: Result<(Box<[u8]>, Box<[u8]>), rocksdb::Error>| match res {
        Ok((key, value)) => (key.to_vec(), value.to_vec()),
        Err(err) => fail_fast_read(op, &err),
    };
    if direction == SeekDirection::Backward
        && let Some(prefix) = key_prefix
    {
        let iterator =
            provider::reverse_prefix_iterator(db, read_options, prefix, read_ahead_config);
        return Box::new(iterator.map(owned));
    }
    let start = key_prefix.unwrap_or(&[]);
    let iterator = provider::iterator_from(db, read_options, start, direction, read_ahead_config);
    let prefix = key_prefix.map(<[u8]>::to_vec);
    Box::new(
        iterator
            .take_while(move |res| match res {
                Ok((key, _)) => prefix
                    .as_deref()
                    .is_none_or(|prefix| key.starts_with(prefix)),
                Err(_) => true,
            })
            .map(owned),
    )
}

impl RocksDbStore {
    /// Executes the existing direct delete through a shared backend handle.
    pub fn delete_raw(&self, key: Vec<u8>) -> StorageResult<()> {
        self.db.delete(&key).map_err(|err| {
            error!(target: "neo", error = %err, "rocksdb delete failed");
            StorageError::Io {
                message: format!("RocksDB delete failed: {err}"),
            }
        })?;
        self.invalidate_read_cache_raw(std::iter::once(key.as_slice()));
        Ok(())
    }

    /// Executes the existing direct write without routing through batching.
    pub fn put_raw(&self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.db.put(&key, &value).map_err(|err| {
            error!(target: "neo", error = %err, "rocksdb put failed");
            StorageError::Io {
                message: format!("RocksDB put failed: {err}"),
            }
        })?;
        self.invalidate_read_cache_raw(std::iter::once(key.as_slice()));
        Ok(())
    }

    #[inline]
    pub(super) fn write_options_for(&self, sync: bool, disable_wal: bool) -> &WriteOptions {
        &self.write_options[usize::from(sync) | (usize::from(disable_wal) << 1)].0
    }

    /// Commits borrowed tracked entries and staged raw arena/owned/singleton puts
    /// directly into RocksDB via a single atomic wire-encoded `WriteBatch`.
    fn commit_tracked_and_raw_arena_impl(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_arena: Option<&crate::persistence::data_cache::RawWriteArena>,
        owned_puts: &[(Vec<u8>, Vec<u8>)],
        singletons: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> StorageResult<()> {
        let has_arena = raw_arena.is_some_and(|a| !a.is_empty());
        if entries.is_empty() && !has_arena && owned_puts.is_empty() && singletons.is_empty() {
            return Ok(());
        }

        let (sync_on_flush, wal_disabled) = {
            let batch_config = self.batch_config.read();
            (batch_config.sync_on_flush, batch_config.disable_wal)
        };
        let write_opts = self.write_options_for(sync_on_flush, wal_disabled);

        let batch = {
            let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::WriteBatchBuild);
            if entries.len() > 1 {
                entries.sort_unstable_by(|(lhs, _), (rhs, _)| {
                    (lhs.id().to_le_bytes(), lhs.key()).cmp(&(rhs.id().to_le_bytes(), rhs.key()))
                });
            }
            build_write_batch_from_tracked_and_raw(entries, raw_arena, owned_puts, singletons)
        };

        let write_result = {
            let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::DatabaseWrite);
            self.db.write_opt(batch, write_opts)
        };
        if let Err(err) = write_result {
            error!(target: "neo", error = %err, "rocksdb direct commit failed");
            return Err(StorageError::CommitFailed(format!(
                "RocksDB write failed: {err}"
            )));
        }
        if wal_disabled {
            self.wal_disabled_write_gen.fetch_add(1, Ordering::AcqRel);
        }

        {
            let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::CacheInvalidation);
            let _gate = self.cache_gate.write();
            self.cache_generation.fetch_add(1, Ordering::AcqRel);
            if let Some(cache) = &self.read_cache
                && !cache.is_empty()
            {
                if !entries.is_empty() {
                    cache.remove_batch(entries.iter().map(|(key, _)| *key));
                }
                if let Some(arena) = raw_arena
                    && !arena.is_empty()
                {
                    cache.remove_batch_raw_with_namespace_mask(
                        arena.namespace_mask(),
                        arena.iter().map(|(raw_key, _)| raw_key),
                    );
                }
                if !owned_puts.is_empty() || !singletons.is_empty() {
                    let mut mask = 0u64;
                    for (raw_key, _) in owned_puts.iter().chain(singletons.iter()) {
                        mask |= raw_storage_key_namespace_bit(raw_key);
                    }
                    cache.remove_batch_raw_with_namespace_mask(
                        mask,
                        owned_puts
                            .iter()
                            .chain(singletons.iter())
                            .map(|(raw_key, _)| raw_key.as_slice()),
                    );
                }
            }
        }

        Ok(())
    }

    fn commit_tracked_and_raw_entries_impl(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> StorageResult<()> {
        self.commit_tracked_and_raw_arena_impl(entries, None, raw_puts, &[], profiler)
    }

    /// Executes the existing WAL-backed synchronous direct write.
    pub fn put_sync_raw(&self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        let options = self.write_options_for(true, false);
        self.db.put_opt(&key, &value, options).map_err(|err| {
            error!(target: "neo", error = %err, "rocksdb put_sync failed");
            StorageError::Io {
                message: format!("RocksDB put_sync failed: {err}"),
            }
        })?;
        self.invalidate_read_cache_raw(std::iter::once(key.as_slice()));
        Ok(())
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for RocksDbStore {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.delete_raw(key)
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.put_raw(key, value)
    }

    fn put_sync(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.put_sync_raw(key, value)
    }
}

impl Store for RocksDbStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        self.snapshot_for(self)
    }

    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
        self.snapshot_handlers.register(handler);
    }

    fn enable_fast_sync_mode(&self) {
        RocksDbStore::enable_fast_sync_mode(self);
    }

    fn disable_fast_sync_mode(&self) {
        RocksDbStore::disable_fast_sync_mode(self);
    }

    fn enable_catch_up_mode(&self) {
        RocksDbStore::enable_catch_up_mode(self);
    }

    fn disable_catch_up_mode(&self) {
        RocksDbStore::disable_catch_up_mode(self);
    }

    fn compact_all(&self) {
        if let Err(err) = RocksDbStore::compact_all(self) {
            warn!(target: "neo", error = %err, "manual full-range compaction failed");
        }
    }

    fn level_file_counts(&self) -> Vec<(u32, u64)> {
        RocksDbStore::level_file_counts(self)
    }

    fn flush(&self) {
        if let Err(err) = self.flush_batch_writes() {
            warn!(target: "neo", error = %err, "failed to flush pending RocksDB batch writes");
        }
        self.flush_memtables();
    }

    fn try_flush_durable(&self) -> StorageResult<()> {
        RocksDbStore::try_flush_durable(self)
    }

    fn supports_durable_writes(&self) -> bool {
        true
    }

    fn supports_direct_commit(&self) -> bool {
        true
    }

    fn checkpoint(&self, path: &Path) -> StorageResult<()> {
        RocksDbStore::checkpoint(self, path)
    }

    fn key_space_sizes(&self, prefix_len: usize) -> StorageResult<StoreKeySpaceReport> {
        RocksDbStore::key_space_sizes(self, prefix_len)
    }

    fn state_generation(&self) -> u64 {
        self.read_cache_generation()
    }

    fn commit_tracked_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        Some(self.commit_tracked_and_raw_entries_impl(entries, &[], profiler))
    }

    fn commit_tracked_and_raw_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        Some(self.commit_tracked_and_raw_entries_impl(entries, raw_puts, profiler))
    }

    fn commit_tracked_and_raw_arena(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &crate::persistence::data_cache::RawWriteArena,
        owned_puts: &[(Vec<u8>, Vec<u8>)],
        singletons: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        Some(self.commit_tracked_and_raw_arena_impl(
            entries,
            Some(raw_puts),
            owned_puts,
            singletons,
            profiler,
        ))
    }

    fn cache_stats(&self) -> Option<StoreCacheStats> {
        Some(RocksDbStore::cache_stats(self))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn acceleration_stats(&self) -> Option<StoreAccelerationStats> {
        // The buffer object always exists, but it only produces telemetry once a
        // write path stages operations into it. The current snapshot commit path
        // calls `db.write_opt` directly, so an idle buffer is reported as absent
        // instead of as a component that is assumed to be working.
        let write_buffer = self.batch_committer.buffer.stats_snapshot();
        let write_buffer_active =
            write_buffer.batches_flushed > 0 || write_buffer.pending_operations > 0;
        Some(StoreAccelerationStats {
            read_cache: self.read_cache.as_ref().map(|cache| cache.stats()),
            write_buffer: write_buffer_active.then_some(write_buffer),
        })
    }
}

impl Clone for RocksDbStore {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            snapshot_handlers: SnapshotHandlers::default(),
            batch_committer: Arc::clone(&self.batch_committer),
            batch_config: Arc::clone(&self.batch_config),
            opening_batch_config: self.opening_batch_config,
            write_options: Arc::clone(&self.write_options),
            read_cache: self.read_cache.clone(),
            read_ahead_config: self.read_ahead_config,
            caches: self.caches.clone(),
            cache_generation: Arc::clone(&self.cache_generation),
            cache_gate: Arc::clone(&self.cache_gate),
            wal_disabled_write_gen: Arc::clone(&self.wal_disabled_write_gen),
            flushed_memtable_gen: Arc::clone(&self.flushed_memtable_gen),
        }
    }
}

impl Drop for RocksDbStore {
    fn drop(&mut self) {
        if let Err(err) = self.flush_batch_writes() {
            warn!(
                target: "neo",
                error = %err,
                "RocksDbStore: failed to flush pending batch writes during drop"
            );
        }
    }
}
