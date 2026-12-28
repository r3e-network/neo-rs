//! Block state-reads cache and lifecycle hooks (`getblockstatereads`).
//!
//! Collectors capture canonical storage point reads while a block executes.
//! Captured read-sets become visible to RPC only after the owning physical store
//! commit succeeds (single-block commit, or atomic batch physical commit).
//! Blocks without transactions (and genesis) resolve to explicit empty read-sets
//! (`reads: []`) tracked compactly via persisted completed-height intervals
//! (`b"R"`), avoiding millions of individual empty keys in the feature store
//! while failing closed (`None`) for any uncovered height.

use crate::neo_system::NeoSystem;
use neo_storage::BlockStateReadsCollector;
use neo_storage::persistence::{
    ReadOnlyStoreGeneric, Store, StoreSnapshot, WriteStore, with_exclusive_snapshot,
};
use parking_lot::{Mutex, RwLock};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

const DISK_VALUE_VERSION: u8 = 1;
const DISK_VALUE_VERSION_ZSTD: u8 = 2;
const DISK_ZSTD_MIN_BYTES: usize = 128;
const MAX_STATE_READS_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const DISK_RANGES_KEY: &[u8] = b"R";
const DISK_RANGES_VERSION: u8 = 1;

/// Completed read-set heights recorded at an offline checkpoint, including
/// empty read-sets. These counts describe the index, not an execution replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateReadsSnapshotCoverage {
    /// First height in the final uninterrupted run through the snapshot tip.
    pub continuous_from: u32,
    /// Total heights across all runs, including genesis when present.
    pub covered_blocks: u64,
    /// Number of disjoint, coalesced runs.
    pub ranges: u64,
}

/// Check a sorted StateReads section without expanding ranges into block rows.
#[derive(Debug, Default)]
pub struct StateReadsSnapshotAudit {
    completed: BTreeMap<u32, u32>,
    last_height: Option<u32>,
    failed: bool,
}

impl StateReadsSnapshotAudit {
    /// Observe one logical record, starting with R and then strictly increasing
    /// S keys. A failed record invalidates the whole section.
    pub fn observe(&mut self, key: &[u8], value: &[u8], tip: u32) -> Result<(), String> {
        if self.failed {
            return Err("state-reads snapshot audit already failed".into());
        }
        self.failed = true;
        if key == DISK_RANGES_KEY {
            if !self.completed.is_empty() {
                return Err("duplicate state-reads completed ranges".into());
            }
            self.completed = snapshot_ranges(value, tip, tip)?;
        } else {
            self.tail_start(tip)?;
            let height = StateReadsService::verify_snapshot_entry(key, value, tip)?;
            if self.last_height.is_some_and(|last| height <= last) {
                return Err("state-reads snapshot heights must be strictly increasing".into());
            }
            if !ranges_contain(&self.completed, height) {
                return Err(format!(
                    "state-reads record at {height} outside completed ranges"
                ));
            }
            self.last_height = Some(height);
        }
        self.failed = false;
        Ok(())
    }

    fn tail_start(&self, tip: u32) -> Result<u32, String> {
        let (&start, &end) = self
            .completed
            .last_key_value()
            .ok_or("missing state-reads completed ranges")?;
        if end != tip {
            return Err("state-reads snapshot tip changed".into());
        }
        Ok(start)
    }

    /// Summarize only the intervals declared by R. An absent S row counts as
    /// an empty read-set inside a run and contributes nothing in a gap.
    pub fn finish(&self, tip: u32) -> Result<StateReadsSnapshotCoverage, String> {
        if self.failed {
            return Err("state-reads snapshot audit already failed".into());
        }
        Ok(StateReadsSnapshotCoverage {
            continuous_from: self.tail_start(tip)?,
            covered_blocks: self
                .completed
                .iter()
                .map(|(&start, &end)| u64::from(end) - u64::from(start) + 1)
                .sum(),
            ranges: self.completed.len() as u64,
        })
    }
}

/// Bounded in-memory retention limits for committed block read-sets.
#[derive(Debug, Clone, Copy)]
pub struct StateReadsConfig {
    /// Maximum number of committed block heights retained in memory.
    pub max_cached_blocks: usize,
    /// Approximate byte budget for committed read-sets held in memory.
    pub max_cached_bytes: usize,
    /// Optional sliding window of recent blocks retained on disk (`None` retains
    /// all heights). Pruned heights are removed from both `b'S'` records and
    /// `completed_ranges` so RPC continues to fail closed (`None`) instead of
    /// fabricating empty read-sets.
    pub retention_blocks: Option<u32>,
}

impl Default for StateReadsConfig {
    fn default() -> Self {
        Self {
            max_cached_blocks: 65_536,
            max_cached_bytes: 1024 * 1024 * 1024,
            retention_blocks: None,
        }
    }
}

/// Immutable committed state-reads for a block (`(composite_key, value)` pairs).
#[derive(Debug)]
pub struct BlockStateReadsEntry {
    /// Sorted by composite key; non-null even when empty.
    pub reads: Vec<(Vec<u8>, Vec<u8>)>,
    /// Approximate heap bytes retained by this entry.
    pub size_bytes: usize,
}

impl BlockStateReadsEntry {
    fn from_pairs(reads: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
        let size_bytes = std::mem::size_of::<Self>()
            + reads
                .iter()
                .map(|(k, v)| k.len() + v.len() + 32)
                .sum::<usize>();
        Self { reads, size_bytes }
    }
}

#[derive(Default)]
struct StateReadsInner {
    pending: BTreeMap<u32, Arc<BlockStateReadsCollector>>,
    committed: BTreeMap<u32, Arc<BlockStateReadsEntry>>,
    committed_bytes: usize,
    /// Disjoint coalesced inclusive `[start, end]` intervals whose heights have
    /// been committed to the persistent feature store. Heights covered here
    /// without a `b'S' || height_be` record serve an explicit empty read-set.
    completed_ranges: BTreeMap<u32, u32>,
    /// Successful feature-store publications, including same-height replacements.
    disk_revision: u64,
    /// Online batches already visible in RAM but still waiting for the disk writer.
    waiting_writers: usize,
}

/// Node-wide state-reads registry shared by persistence and the RPC handler.
pub struct StateReadsService {
    enabled: AtomicBool,
    config: RwLock<StateReadsConfig>,
    inner: Mutex<StateReadsInner>,
    disk_write_lock: Mutex<()>,
    disk_store: OnceLock<Arc<dyn Store>>,
    empty_entry: Arc<BlockStateReadsEntry>,
}

impl std::fmt::Debug for StateReadsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("StateReadsService")
            .field("enabled", &self.is_enabled())
            .field("pending_blocks", &inner.pending.len())
            .field("committed_blocks", &inner.committed.len())
            .field("committed_bytes", &inner.committed_bytes)
            .field("completed_range_segments", &inner.completed_ranges.len())
            .field("has_disk_store", &self.disk_store.get().is_some())
            .finish()
    }
}

impl Default for StateReadsService {
    fn default() -> Self {
        Self::new(StateReadsConfig::default())
    }
}

impl StateReadsService {
    /// Creates a disabled service with the supplied retention limits.
    #[must_use]
    pub fn new(config: StateReadsConfig) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            config: RwLock::new(config),
            inner: Mutex::new(StateReadsInner::default()),
            disk_write_lock: Mutex::new(()),
            disk_store: OnceLock::new(),
            empty_entry: Arc::new(BlockStateReadsEntry::from_pairs(Vec::new())),
        }
    }

    /// Enables or disables collection and RPC serving.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    /// Returns whether state-reads are enabled.
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Returns whether a persistent feature store is attached.
    #[inline]
    pub fn has_persistent_store(&self) -> bool {
        self.disk_store.get().is_some()
    }

    /// Dedicated logical KV store for offline export or restore. The caller
    /// must quiesce publication and flush the restored store before resuming.
    #[must_use]
    pub fn persistent_store(&self) -> Option<Arc<dyn Store>> {
        self.disk_store.get().cloned()
    }

    /// Checks one logical row during offline transfer. The range table is
    /// authoritative for empty blocks; only non-empty read sets get S rows.
    pub fn verify_snapshot_record(key: &[u8], value: &[u8], tip: u32) -> Result<(), String> {
        if key == DISK_RANGES_KEY {
            return snapshot_ranges(value, tip, tip).map(drop);
        }
        Self::verify_snapshot_entry(key, value, tip).map(|_| ())
    }

    fn verify_snapshot_entry(key: &[u8], value: &[u8], tip: u32) -> Result<u32, String> {
        let [b'S', a, b, c, d] = key else {
            return Err("invalid state-reads snapshot key".into());
        };
        let height = u32::from_be_bytes([*a, *b, *c, *d]);
        if height > tip {
            return Err(format!("state-reads record at {height} exceeds tip {tip}"));
        }

        let decompressed;
        let raw = if let Some(body) = value.strip_prefix(&[DISK_VALUE_VERSION_ZSTD]) {
            decompressed = neo_primitives::codec::compression::decompress(
                body,
                neo_primitives::codec::compression::CompressionAlgorithm::Zstd,
                MAX_STATE_READS_DECOMPRESSED_BYTES,
            )
            .map_err(|err| format!("state-reads zstd decode failed: {err}"))?;
            decompressed.as_slice()
        } else {
            value
        };
        let reads = decode_entry_bytes_v1(raw)?;
        // The live decoder accepts historical trailing bytes. Snapshot rows
        // must contain exactly the declared sorted and unique reads.
        let len = 5 + reads
            .iter()
            .map(|(k, v)| 8 + k.len() + v.len())
            .sum::<usize>();
        if raw.len() != len || reads.is_empty() || !reads.is_sorted_by(|a, b| a.0 < b.0) {
            return Err(format!("invalid state-reads snapshot record at {height}"));
        }
        Ok(height)
    }

    /// Check the persisted index on restart without republishing it. Blocks
    /// after a completed restore can lag the ledger or have missing read sets.
    pub fn verify_restored_progress(&self, checkpoint: u32, ledger_tip: u32) -> Result<(), String> {
        let _disk_guard = self.disk_write_lock.lock();
        self.stored_ranges(checkpoint, ledger_tip).map(drop)
    }

    fn stored_ranges(&self, checkpoint: u32, tip: u32) -> Result<BTreeMap<u32, u32>, String> {
        if !self.is_enabled() {
            return Err("state-reads collection is disabled".into());
        }
        let store = self
            .disk_store
            .get()
            .ok_or("state-reads requires a persistent store")?;
        let snapshot = store
            .try_snapshot()
            .map_err(|err| format!("open restored state-reads snapshot: {err}"))?;
        let raw = snapshot
            .try_get_bytes(DISK_RANGES_KEY)
            .ok_or("missing state-reads completed ranges")?;
        let completed_ranges = snapshot_ranges(&raw, checkpoint, tip)?;

        // Probe only the first S key after each interval, in the same view
        // as R. Avoid reading every block twice during a full import.
        let next_key = |after: Option<&[u8]>| {
            snapshot
                .seek_limited_bytes(Some(b"S"), after, neo_storage::SeekDirection::Forward, 1)
                .pop()
                .map(|(key, _)| key)
        };
        let mut previous: Option<Vec<u8>> = None;
        for (&start, &end) in &completed_ranges {
            if start > 0 && next_key(previous.as_deref()).is_some_and(|key| key < disk_key(start)) {
                return Err("state-reads record outside completed ranges".into());
            }
            previous = Some(disk_key(end));
        }
        if next_key(previous.as_deref()).is_some() {
            return Err("state-reads record after the last completed range".into());
        }
        Ok(completed_ranges)
    }

    /// Publishes a restored offline snapshot after per-row validation. Gaps
    /// and a pruned prefix are allowed, but no S row may claim such a height.
    pub fn reload_snapshot(&self, tip: u32) -> Result<(), String> {
        let _disk_guard = self.disk_write_lock.lock();
        let completed_ranges = self.stored_ranges(tip, tip)?;
        let mut inner = self.inner.lock();
        if inner.waiting_writers != 0 {
            return Err("cannot reload state-reads while a writer is waiting".into());
        }
        *inner = StateReadsInner {
            completed_ranges,
            disk_revision: inner.disk_revision.wrapping_add(1),
            ..StateReadsInner::default()
        };
        Ok(())
    }

    /// Returns the configured disk sliding-window size in blocks (`None` = unlimited).
    #[must_use]
    pub fn retention_blocks(&self) -> Option<u32> {
        self.config.read().retention_blocks.filter(|&w| w > 0)
    }

    /// Updates in-memory retention limits and evicts excess entries.
    pub fn set_config(&self, config: StateReadsConfig) {
        *self.config.write() = config;
        let mut inner = self.inner.lock();
        Self::evict_locked(&mut inner, &config);
    }

    /// Attaches a dedicated feature store used to retain committed read-sets
    /// across node restarts. Must never be the canonical chain state store.
    pub fn set_persistent_store(&self, store: Arc<dyn Store>) {
        let loaded_ranges = {
            let snapshot = store.snapshot();
            ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::try_get(
                snapshot.as_ref(),
                &DISK_RANGES_KEY.to_vec(),
            )
            .and_then(|raw| decode_completed_ranges(&raw).ok())
            .unwrap_or_default()
        };
        if self.disk_store.set(store).is_ok() && !loaded_ranges.is_empty() {
            let mut inner = self.inner.lock();
            inner.disk_revision = inner.disk_revision.wrapping_add(1);
            for (start, end) in loaded_ranges {
                merge_range(&mut inner.completed_ranges, start, end);
            }
        }
    }

    /// Enables storage-level fast-sync mode on the persistent feature store, if any.
    pub fn enable_fast_sync_mode(&self) {
        if let Some(store) = self.disk_store.get() {
            store.enable_fast_sync_mode();
        }
    }

    /// Disables storage-level fast-sync mode on the persistent feature store, if any.
    pub fn disable_fast_sync_mode(&self) {
        if let Some(store) = self.disk_store.get() {
            store.disable_fast_sync_mode();
        }
    }

    /// Flushes the persistent feature store durably (fail-closed). No-op if memory-only.
    pub fn try_flush_durable(&self) -> Result<(), String> {
        let Some(store) = self.disk_store.get() else {
            return Ok(());
        };
        store
            .try_flush_durable()
            .map_err(|err| format!("state-reads durable flush failed: {err}"))
    }

    /// Best-effort flush of the persistent feature store.
    pub fn flush(&self) {
        if let Some(store) = self.disk_store.get() {
            store.flush();
        }
    }

    /// Wipes all committed/pending in-memory state-read entries and deletes all
    /// persisted records from the attached feature store (used when rolling back
    /// a rejected or incomplete offline state import).
    pub fn reset_all(&self) -> Result<(), String> {
        let _disk_guard = self.disk_write_lock.lock();
        if let Some(store) = self.disk_store.get() {
            neo_storage::persistence::store_snapshot::clear_store_for_recovery(
                store.as_ref(),
                None,
            )?;
        }
        let mut inner = self.inner.lock();
        inner.pending.clear();
        inner.committed.clear();
        inner.committed_bytes = 0;
        inner.completed_ranges.clear();
        inner.disk_revision = inner.disk_revision.wrapping_add(1);
        Ok(())
    }

    /// Returns the highest height `h` such that every height in `0..=h` has been
    /// committed to the persistent feature store.
    #[must_use]
    pub fn contiguous_completed_height(&self) -> Option<u32> {
        self.inner.lock().completed_ranges.get(&0).copied()
    }

    /// Starts a canonical collection scope for `height` before OnPersist runs.
    pub fn begin_block(&self, height: u32) -> Arc<BlockStateReadsCollector> {
        let collector = Arc::new(BlockStateReadsCollector::new());
        self.inner
            .lock()
            .pending
            .insert(height, Arc::clone(&collector));
        collector
    }

    /// Drops an uncommitted collector (block persist failed).
    pub fn abort_block(&self, height: u32) {
        self.inner.lock().pending.remove(&height);
    }

    /// Drops all pending collectors in an inclusive height range (batch failed).
    pub fn abort_range(&self, min_height: u32, max_height: u32) {
        self.inner
            .lock()
            .pending
            .retain(|height, _| *height < min_height || *height > max_height);
    }

    /// Publishes collectors for blocks whose physical store commit succeeded.
    ///
    /// Persistence durability comes first: feature-store persistence is
    /// best-effort and never fails block commit. If the feature store write
    /// fails, the in-memory copy still serves RPC until evicted.
    pub fn commit_blocks<I>(&self, heights: I)
    where
        I: IntoIterator<Item = u32>,
    {
        self.commit_batch_heights(heights, std::iter::empty());
    }

    /// Publishes explicit empty read-sets for committed blocks that executed no
    /// transactions (or genesis), matching NeoGo's `reads: []` semantics.
    pub fn commit_empty_blocks<I>(&self, heights: I)
    where
        I: IntoIterator<Item = u32>,
    {
        self.commit_batch_heights(std::iter::empty(), heights);
    }

    /// Atomically publishes both transaction-bearing collectors and empty blocks
    /// from one physical commit into memory and (if configured) one single
    /// feature-store transaction.
    pub fn commit_batch_heights<R, E>(&self, read_heights: R, empty_heights: E)
    where
        R: IntoIterator<Item = u32>,
        E: IntoIterator<Item = u32>,
    {
        let config = *self.config.read();
        let mut disk_non_empty: Vec<(u32, Arc<BlockStateReadsEntry>)> = Vec::new();
        let mut all_heights: Vec<u32> = Vec::new();
        let store = {
            let mut inner = self.inner.lock();
            for height in read_heights {
                if let Some(collector) = inner.pending.remove(&height) {
                    let pairs = collector.drain_sorted();
                    let entry = if pairs.is_empty() {
                        Arc::clone(&self.empty_entry)
                    } else {
                        Arc::new(BlockStateReadsEntry::from_pairs(pairs))
                    };
                    if let Some(old) = inner.committed.insert(height, Arc::clone(&entry)) {
                        inner.committed_bytes =
                            inner.committed_bytes.saturating_sub(old.size_bytes);
                    }
                    inner.committed_bytes = inner.committed_bytes.saturating_add(entry.size_bytes);
                    all_heights.push(height);
                }
            }
            let read_count = all_heights.len();
            for height in empty_heights {
                inner.pending.remove(&height);
                let entry = Arc::clone(&self.empty_entry);
                if let Some(old) = inner.committed.insert(height, Arc::clone(&entry)) {
                    inner.committed_bytes = inner.committed_bytes.saturating_sub(old.size_bytes);
                }
                inner.committed_bytes = inner.committed_bytes.saturating_add(entry.size_bytes);
                all_heights.push(height);
            }
            let store = self.disk_store.get().filter(|_| !all_heights.is_empty());
            if store.is_some() {
                // Collect the final value before eviction. Explicit empties
                // take precedence even if a collector had the same height.
                for &height in &all_heights[..read_count] {
                    let entry = &inner.committed[&height];
                    if !entry.reads.is_empty() {
                        disk_non_empty.push((height, entry.clone()));
                    }
                }
                inner.waiting_writers += 1;
            }
            Self::evict_locked(&mut inner, &config);
            store
        };

        if let Some(store) = store {
            let _disk_guard = self.disk_write_lock.lock();
            let mut next_ranges = {
                let mut inner = self.inner.lock();
                inner.waiting_writers -= 1;
                inner.completed_ranges.clone()
            };
            let previous_tip = next_ranges.values().next_back().copied();
            merge_heights(&mut next_ranges, &mut all_heights);
            // merge_heights sorts the batch. Appending new blocks needs no
            // point lookups or per-block tombstones for empty reads.
            let replaced = previous_tip.map_or(0, |tip| all_heights.partition_point(|&h| h <= tip));
            let prune_cutoff = config
                .retention_blocks
                .filter(|&w| w > 0)
                .and_then(|window| {
                    next_ranges
                        .values()
                        .next_back()
                        .copied()
                        .and_then(|tip| tip.checked_sub(window))
                });
            if let Some(cutoff) = prune_cutoff {
                trim_ranges_through(&mut next_ranges, cutoff);
            }
            match persist_entries_and_ranges(
                store,
                &disk_non_empty,
                &all_heights[..replaced],
                &next_ranges,
                prune_cutoff,
            ) {
                Ok(()) => {
                    let mut inner = self.inner.lock();
                    inner.disk_revision = inner.disk_revision.wrapping_add(1);
                    inner.completed_ranges = next_ranges;
                    if let Some(cutoff) = prune_cutoff {
                        evict_memory_through(&mut inner, cutoff);
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        target: "neo::state_reads",
                        non_empty = disk_non_empty.len(),
                        total_heights = all_heights.len(),
                        %error,
                        "failed to persist block state-reads to feature store (serving from memory)"
                    );
                }
            }
        }
    }

    /// Commits a pre-computed contiguous range `[start_height..=end_height]`
    /// produced by an offline parallel replay worker in one feature-store
    /// transaction.
    ///
    /// Only non-empty blocks are written as `b'S' || height_be` records; all
    /// empty blocks inside `[start_height..=end_height]` are covered atomically
    /// by updating the compact `b"R"` completed-ranges table.
    pub fn commit_range_batch(
        &self,
        start_height: u32,
        end_height: u32,
        mut non_empty: Vec<(u32, Vec<(Vec<u8>, Vec<u8>)>)>,
    ) -> Result<(), String> {
        if non_empty
            .iter()
            .any(|(h, _)| !(start_height..=end_height).contains(h))
        {
            return Err("state-reads record outside replay range".into());
        }
        if start_height > end_height {
            return Ok(());
        }
        non_empty.sort_unstable_by_key(|(height, _)| *height);
        if non_empty.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err("duplicate state-reads replay height".into());
        }

        if let Some(store) = self.disk_store.get() {
            let _disk_guard = self.disk_write_lock.lock();
            let retention = self.config.read().retention_blocks.filter(|&w| w > 0);
            let mut next_ranges = self.inner.lock().completed_ranges.clone();
            let overlaps = next_ranges
                .range(..=end_height)
                .next_back()
                .is_some_and(|(_, &last)| last >= start_height);
            merge_range(&mut next_ranges, start_height, end_height);
            let prune_cutoff = retention.and_then(|window| {
                next_ranges
                    .values()
                    .next_back()
                    .copied()
                    .and_then(|tip| tip.checked_sub(window))
            });
            if let Some(cutoff) = prune_cutoff {
                trim_ranges_through(&mut next_ranges, cutoff);
            }

            let mut snapshot: Arc<dyn StoreSnapshot> = store.snapshot();
            with_exclusive_snapshot(&mut snapshot, "state-reads range batch write", |snapshot| {
                // In a replay, missing S rows explicitly mean empty. Remove
                // the old sparse rows before adding this range's replacements.
                if overlaps {
                    delete_replayed_range(snapshot, start_height, end_height)?;
                }
                for (height, reads) in &non_empty {
                    if prune_cutoff.is_some_and(|c| *height <= c) {
                        continue;
                    }
                    if !reads.is_empty() {
                        WriteStore::put(snapshot, disk_key(*height), encode_entry_bytes(reads))
                            .map_err(|err| format!("state-reads put failed: {err}"))?;
                    }
                }
                if let Some(cutoff) = prune_cutoff {
                    delete_disk_entries_through(snapshot, cutoff)?;
                }
                WriteStore::put(
                    snapshot,
                    DISK_RANGES_KEY.to_vec(),
                    encode_completed_ranges(&next_ranges),
                )
                .map_err(|err| format!("state-reads ranges put failed: {err}"))?;
                snapshot
                    .try_commit()
                    .map_err(|err| format!("state-reads commit failed: {err}"))
            })?;

            // Keep in-memory cache coherent with disk without bloating RAM on
            // historical offline ranges.
            let mut inner = self.inner.lock();
            inner.disk_revision = inner.disk_revision.wrapping_add(1);
            inner.completed_ranges = next_ranges;
            inner
                .pending
                .retain(|height, _| *height < start_height || *height > end_height);
            if let Some(cutoff) = prune_cutoff {
                evict_memory_through(&mut inner, cutoff);
            }
            let stale: Vec<u32> = inner
                .committed
                .range(start_height..=end_height)
                .map(|(&h, _)| h)
                .collect();
            for h in stale {
                if let Some(old) = inner.committed.remove(&h) {
                    inner.committed_bytes = inner.committed_bytes.saturating_sub(old.size_bytes);
                }
            }
            return Ok(());
        }

        // Memory-only fallback (tests without persistent store).
        let config = *self.config.read();
        let mut non_empty_map: BTreeMap<u32, Vec<(Vec<u8>, Vec<u8>)>> =
            non_empty.into_iter().collect();
        let mut inner = self.inner.lock();
        for height in start_height..=end_height {
            inner.pending.remove(&height);
            let entry = match non_empty_map.remove(&height) {
                Some(pairs) if !pairs.is_empty() => {
                    Arc::new(BlockStateReadsEntry::from_pairs(pairs))
                }
                _ => Arc::clone(&self.empty_entry),
            };
            if let Some(old) = inner.committed.insert(height, Arc::clone(&entry)) {
                inner.committed_bytes = inner.committed_bytes.saturating_sub(old.size_bytes);
            }
            inner.committed_bytes = inner.committed_bytes.saturating_add(entry.size_bytes);
        }
        Self::evict_locked(&mut inner, &config);
        Ok(())
    }

    fn evict_locked(inner: &mut StateReadsInner, config: &StateReadsConfig) {
        let max_blocks = config.max_cached_blocks.max(1);
        let max_bytes = config.max_cached_bytes.max(1);
        while inner.committed.len() > max_blocks {
            let Some((_, removed)) = inner.committed.pop_first() else {
                break;
            };
            inner.committed_bytes = inner.committed_bytes.saturating_sub(removed.size_bytes);
        }
        while inner.committed_bytes > max_bytes && inner.committed.len() > 1 {
            let Some((_, removed)) = inner.committed.pop_first() else {
                break;
            };
            inner.committed_bytes = inner.committed_bytes.saturating_sub(removed.size_bytes);
        }
    }

    /// Looks up a committed block read-set from memory or the persistent feature store.
    /// Returns `None` for heights never captured locally (e.g. pre-fast-sync or
    /// outside the retention window and feature store). Never fabricates `[]`
    /// for an unknown height.
    pub fn get_block(&self, height: u32) -> Option<Arc<BlockStateReadsEntry>> {
        self.get_block_with(height, |store| Some(store.snapshot()))
    }

    /// For read-only RPC queries, treat an unavailable snapshot as a missing
    /// observation. Never infer an empty read-set if opening the store failed.
    pub fn try_get_block(&self, height: u32) -> Option<Arc<BlockStateReadsEntry>> {
        self.get_block_with(height, |store| store.try_snapshot().ok())
    }

    // Called with the cache locked. Never wait for the writer, which takes
    // the locks in the opposite order when publishing a committed range.
    fn matches_disk_view(&self, inner: &StateReadsInner, revision: u64) -> bool {
        inner.disk_revision == revision
            && inner.waiting_writers == 0
            && self.disk_write_lock.try_lock().is_some()
    }

    fn get_block_with(
        &self,
        height: u32,
        open_snapshot: impl FnOnce(&dyn Store) -> Option<Arc<dyn StoreSnapshot>>,
    ) -> Option<Arc<BlockStateReadsEntry>> {
        let revision = {
            let inner = self.inner.lock();
            if let Some(entry) = inner.committed.get(&height) {
                return Some(Arc::clone(entry));
            }
            inner.disk_revision
        };
        let store = self.disk_store.get()?;
        let snapshot = open_snapshot(store.as_ref())?;
        if let Some(raw) = snapshot.try_get(&disk_key(height)) {
            drop(snapshot);
            return decode_entry_bytes(&raw).ok().map(|pairs| {
                let entry = if pairs.is_empty() {
                    Arc::clone(&self.empty_entry)
                } else {
                    Arc::new(BlockStateReadsEntry::from_pairs(pairs))
                };
                // Best-effort warm into bounded memory cache.
                let mut inner = self.inner.lock();
                if !inner.committed.contains_key(&height)
                    && self.matches_disk_view(&inner, revision)
                {
                    inner.committed_bytes = inner.committed_bytes.saturating_add(entry.size_bytes);
                    inner.committed.insert(height, Arc::clone(&entry));
                    let config = *self.config.read();
                    Self::evict_locked(&mut inner, &config);
                }
                Arc::clone(inner.committed.get(&height).unwrap_or(&entry))
            });
        }
        {
            let inner = self.inner.lock();
            if self.matches_disk_view(&inner, revision) {
                return ranges_contain(&inner.completed_ranges, height)
                    .then(|| Arc::clone(&self.empty_entry));
            }
        }
        // A publisher overlapped this miss. Only the same snapshot can tell
        // whether the missing record represented a completed empty block.
        let ranges = snapshot.try_get_bytes(DISK_RANGES_KEY)?;
        drop(snapshot);
        let covered = completed_range_pairs(&ranges)
            .ok()?
            .any(|(start, end)| start <= height && height <= end);
        covered.then(|| Arc::clone(&self.empty_entry))
    }
}

impl NeoSystem {
    /// Returns the node-wide state-reads service.
    #[must_use]
    pub fn state_reads(&self) -> Arc<StateReadsService> {
        Arc::clone(&self.state_reads)
    }
}

fn disk_key(height: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(5);
    key.push(b'S');
    key.extend_from_slice(&height.to_be_bytes());
    key
}

fn merge_range(ranges: &mut BTreeMap<u32, u32>, mut start: u32, mut end: u32) {
    if start > end {
        return;
    }
    if let Some((&prev_start, &prev_end)) = ranges.range(..=start).next_back()
        && prev_end.saturating_add(1) >= start
    {
        start = prev_start;
        end = end.max(prev_end);
    }
    let upper = end.saturating_add(1);
    let to_merge: Vec<(u32, u32)> = ranges.range(start..=upper).map(|(&s, &e)| (s, e)).collect();
    for (s, e) in to_merge {
        ranges.remove(&s);
        end = end.max(e);
    }
    ranges.insert(start, end);
}

fn merge_heights(ranges: &mut BTreeMap<u32, u32>, heights: &mut [u32]) {
    if heights.is_empty() {
        return;
    }
    heights.sort_unstable();
    let mut run_start = heights[0];
    let mut run_end = heights[0];
    for &h in &heights[1..] {
        if h <= run_end.saturating_add(1) {
            run_end = run_end.max(h);
        } else {
            merge_range(ranges, run_start, run_end);
            run_start = h;
            run_end = h;
        }
    }
    merge_range(ranges, run_start, run_end);
}

fn ranges_contain(ranges: &BTreeMap<u32, u32>, height: u32) -> bool {
    ranges
        .range(..=height)
        .next_back()
        .is_some_and(|(_, &end)| height <= end)
}

fn encode_completed_ranges(ranges: &BTreeMap<u32, u32>) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 + ranges.len() * 8);
    out.push(DISK_RANGES_VERSION);
    out.extend_from_slice(&(ranges.len() as u32).to_le_bytes());
    for (&start, &end) in ranges {
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&end.to_le_bytes());
    }
    out
}

fn decode_completed_ranges(raw: &[u8]) -> Result<Vec<(u32, u32)>, String> {
    let pairs = completed_range_pairs(raw)?;
    let mut ranges = Vec::with_capacity(pairs.len());
    ranges.extend(pairs.filter(|(start, end)| start <= end));
    Ok(ranges)
}

// Restoring a signed snapshot must not silently normalize malformed intervals
// as the legacy best-effort startup loader does.
fn snapshot_ranges(raw: &[u8], checkpoint: u32, tip: u32) -> Result<BTreeMap<u32, u32>, String> {
    let mut ranges = BTreeMap::new();
    let mut previous_end = None::<u32>;
    for (start, end) in completed_range_pairs(raw)? {
        if start > end
            || end > tip
            || previous_end.is_some_and(|last| start <= last.saturating_add(1))
        {
            return Err("invalid state-reads snapshot intervals".into());
        }
        ranges.insert(start, end);
        previous_end = Some(end);
    }
    if previous_end.is_none_or(|last| last < checkpoint) {
        return Err(format!(
            "state-reads snapshot does not cover tip {checkpoint}"
        ));
    }
    Ok(ranges)
}

fn completed_range_pairs(
    raw: &[u8],
) -> Result<impl ExactSizeIterator<Item = (u32, u32)> + '_, String> {
    if raw.first().copied() != Some(DISK_RANGES_VERSION) || raw.len() < 5 {
        return Err("invalid state-reads completed ranges header".to_string());
    }
    let count = u32::from_le_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
    let expected_len = 5usize
        .checked_add(count.checked_mul(8).ok_or("ranges length overflow")?)
        .ok_or("ranges length overflow")?;
    if raw.len() != expected_len {
        return Err("truncated state-reads completed ranges record".to_string());
    }
    let (pairs, remainder) = raw[5..].as_chunks::<8>();
    debug_assert!(remainder.is_empty());
    Ok(pairs.iter().map(|pair| {
        let start = u32::from_le_bytes([pair[0], pair[1], pair[2], pair[3]]);
        let end = u32::from_le_bytes([pair[4], pair[5], pair[6], pair[7]]);
        (start, end)
    }))
}

fn trim_ranges_through(ranges: &mut BTreeMap<u32, u32>, cutoff: u32) {
    let mut to_remove = Vec::new();
    let mut to_reinsert = None;
    for (&start, &end) in ranges.range(..=cutoff) {
        to_remove.push(start);
        if end > cutoff
            && let Some(new_start) = cutoff.checked_add(1)
        {
            to_reinsert = Some((new_start, end));
        }
    }
    for key in to_remove {
        ranges.remove(&key);
    }
    if let Some((start, end)) = to_reinsert {
        ranges.insert(start, end);
    }
}

fn evict_memory_through(inner: &mut StateReadsInner, cutoff: u32) {
    let stale: Vec<u32> = inner.committed.range(..=cutoff).map(|(&h, _)| h).collect();
    for h in stale {
        if let Some(old) = inner.committed.remove(&h) {
            inner.committed_bytes = inner.committed_bytes.saturating_sub(old.size_bytes);
        }
    }
}

// Scan only existing S records in the interval, never all block heights.
// A bounded page also limits the amount of old read data held at once.
fn delete_replayed_range(
    snapshot: &mut dyn StoreSnapshot,
    start: u32,
    end: u32,
) -> Result<(), String> {
    const PAGE: usize = 32;
    let mut cursor = start.checked_sub(1).map(disk_key);
    let last = disk_key(end);
    loop {
        let records = snapshot.seek_limited_bytes(
            Some(b"S"),
            cursor.as_deref(),
            neo_storage::SeekDirection::Forward,
            PAGE,
        );
        let more = records.len() == PAGE;
        for (key, _) in records {
            if key > last {
                return Ok(());
            }
            if key.len() != 5 || cursor.as_ref().is_some_and(|prev| prev >= &key) {
                return Err("invalid state-reads key order during replay".into());
            }
            cursor = Some(key.clone());
            WriteStore::delete(snapshot, key)
                .map_err(|err| format!("state-reads replacement failed: {err}"))?;
        }
        if !more || cursor.as_ref() == Some(&last) {
            return Ok(());
        }
    }
}

fn delete_disk_entries_through(
    snapshot: &mut dyn StoreSnapshot,
    cutoff: u32,
) -> Result<(), String> {
    let prefix = vec![b'S'];
    let mut to_delete: Vec<Vec<u8>> = Vec::new();
    for (key, _) in snapshot.find(Some(&prefix), neo_storage::SeekDirection::Forward) {
        if key.len() != 5 || key[0] != b'S' {
            break;
        }
        let h = u32::from_be_bytes([key[1], key[2], key[3], key[4]]);
        if h > cutoff {
            break;
        }
        to_delete.push(key);
    }
    for key in to_delete {
        WriteStore::delete(snapshot, key)
            .map_err(|err| format!("state-reads prune delete failed: {err}"))?;
    }
    Ok(())
}

fn encode_entry_bytes(reads: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let raw = encode_entry_bytes_v1(reads);
    if raw.len() >= DISK_ZSTD_MIN_BYTES
        && let Ok(compressed) = neo_primitives::codec::compression::compress_zstd_level(&raw, 3)
        && 1usize.saturating_add(compressed.len()) < raw.len()
    {
        let mut out = Vec::with_capacity(1 + compressed.len());
        out.push(DISK_VALUE_VERSION_ZSTD);
        out.extend_from_slice(&compressed);
        return out;
    }
    raw
}

fn encode_entry_bytes_v1(reads: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let total: usize = 1
        + 4
        + reads
            .iter()
            .map(|(k, v)| 8 + k.len() + v.len())
            .sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.push(DISK_VALUE_VERSION);
    out.extend_from_slice(&(reads.len() as u32).to_le_bytes());
    for (key, value) in reads {
        out.extend_from_slice(&(key.len() as u32).to_le_bytes());
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(key);
        out.extend_from_slice(value);
    }
    out
}

fn decode_entry_bytes(raw: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
    match raw.first().copied() {
        Some(DISK_VALUE_VERSION) => decode_entry_bytes_v1(raw),
        Some(DISK_VALUE_VERSION_ZSTD) => {
            let decoded = neo_primitives::codec::compression::decompress(
                &raw[1..],
                neo_primitives::codec::compression::CompressionAlgorithm::Zstd,
                MAX_STATE_READS_DECOMPRESSED_BYTES,
            )
            .map_err(|err| format!("state-reads zstd decode failed: {err}"))?;
            decode_entry_bytes_v1(&decoded)
        }
        _ => Err("invalid state-reads record header".to_string()),
    }
}

fn decode_entry_bytes_v1(raw: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
    if raw.first().copied() != Some(DISK_VALUE_VERSION) || raw.len() < 5 {
        return Err("invalid state-reads record header".to_string());
    }
    let count = u32::from_le_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
    let mut cursor = 5usize;
    // Each pair needs two u32 lengths, even for an empty key and value.
    // Bound only the reservation so the first malformed pair still determines the error.
    let max_pairs = (raw.len() - cursor) / 8;
    let mut out = Vec::with_capacity(count.min(max_pairs));
    for _ in 0..count {
        if cursor + 8 > raw.len() {
            return Err("truncated state-reads record".to_string());
        }
        let klen = u32::from_le_bytes([
            raw[cursor],
            raw[cursor + 1],
            raw[cursor + 2],
            raw[cursor + 3],
        ]) as usize;
        let vlen = u32::from_le_bytes([
            raw[cursor + 4],
            raw[cursor + 5],
            raw[cursor + 6],
            raw[cursor + 7],
        ]) as usize;
        cursor += 8;
        if cursor.saturating_add(klen).saturating_add(vlen) > raw.len() {
            return Err("state-reads record length overflow".to_string());
        }
        let key = raw[cursor..cursor + klen].to_vec();
        cursor += klen;
        let value = raw[cursor..cursor + vlen].to_vec();
        cursor += vlen;
        out.push((key, value));
    }
    Ok(out)
}

fn persist_entries_and_ranges(
    store: &Arc<dyn Store>,
    entries: &[(u32, Arc<BlockStateReadsEntry>)],
    replaced: &[u32],
    ranges: &BTreeMap<u32, u32>,
    prune_cutoff: Option<u32>,
) -> Result<(), String> {
    let mut snapshot: Arc<dyn StoreSnapshot> = store.snapshot();
    with_exclusive_snapshot(&mut snapshot, "state-reads batch write", |snapshot| {
        for &height in replaced {
            let key = disk_key(height);
            if snapshot.has_record_bytes(&key) {
                WriteStore::delete(snapshot, key)
                    .map_err(|err| format!("state-reads replacement failed: {err}"))?;
            }
        }
        for (height, entry) in entries {
            if prune_cutoff.is_some_and(|c| *height <= c) {
                continue;
            }
            if !entry.reads.is_empty() {
                WriteStore::put(
                    snapshot,
                    disk_key(*height),
                    encode_entry_bytes(&entry.reads),
                )
                .map_err(|err| format!("state-reads put failed: {err}"))?;
            }
        }
        if let Some(cutoff) = prune_cutoff {
            delete_disk_entries_through(snapshot, cutoff)?;
        }
        WriteStore::put(
            snapshot,
            DISK_RANGES_KEY.to_vec(),
            encode_completed_ranges(ranges),
        )
        .map_err(|err| format!("state-reads ranges put failed: {err}"))?;
        snapshot
            .try_commit()
            .map_err(|err| format!("state-reads commit failed: {err}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_storage::persistence::providers::MemoryStore;

    #[test]
    fn publish_after_commit_and_evict_oldest() {
        let service = StateReadsService::new(StateReadsConfig {
            max_cached_blocks: 2,
            max_cached_bytes: usize::MAX,
            retention_blocks: None,
        });
        service.set_enabled(true);
        assert!(service.get_block(1).is_none());

        let c1 = service.begin_block(1);
        c1.record_bytes(&neo_storage::StorageKey::new(1, vec![0x01]), &[0xAA]);
        assert!(
            service.get_block(1).is_none(),
            "uncommitted collector must not be visible"
        );
        service.commit_blocks([1]);
        assert_eq!(
            service.get_block(1).expect("committed block").reads.len(),
            1
        );

        for height in [2u32, 3] {
            service.begin_block(height);
            service.commit_blocks([height]);
        }
        assert!(
            service.get_block(1).is_none(),
            "oldest entry should be evicted past max_cached_blocks"
        );
        assert!(service.get_block(3).is_some());
    }

    #[test]
    fn abort_removes_pending_without_publishing() {
        let service = StateReadsService::default();
        service.begin_block(10);
        service.abort_block(10);
        service.commit_blocks([10]);
        assert!(service.get_block(10).is_none());
    }

    #[test]
    fn commit_empty_blocks_publishes_explicit_empty_entry() {
        let service = StateReadsService::default();
        assert!(service.get_block(0).is_none());
        service.begin_block(0);
        service.commit_empty_blocks([0]);
        assert!(service.get_block(0).expect("empty entry").reads.is_empty());

        service.begin_block(7);
        service.commit_empty_blocks([7]);
        assert!(service.get_block(7).expect("empty entry").reads.is_empty());
    }

    #[test]
    fn binary_roundtrip_preserves_empty_and_nonempty_entries() {
        let empty = encode_entry_bytes(&[]);
        assert_eq!(
            decode_entry_bytes(&empty).expect("decode empty"),
            Vec::new()
        );

        let pairs = vec![(vec![0x70, 1], vec![0xAA, 0xBB]), (vec![0x70, 2], vec![])];
        let bytes = encode_entry_bytes(&pairs);
        assert_eq!(decode_entry_bytes(&bytes).expect("decode pairs"), pairs);
        assert!(decode_entry_bytes(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn state_read_record_lengths_keep_error_priority_with_inconsistent_counts() {
        let pairs = vec![(vec![], vec![])];
        let mut raw = encode_entry_bytes_v1(&pairs);
        raw.push(0); // Trailing bytes are ignored after the declared entries.
        assert_eq!(decode_entry_bytes(&raw).unwrap(), pairs);
        raw[1..5].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(
            decode_entry_bytes(&raw).unwrap_err(),
            "truncated state-reads record"
        );

        // The first key claims two bytes but only one is available.
        raw[5..9].copy_from_slice(&2u32.to_le_bytes());
        let mut compressed = vec![DISK_VALUE_VERSION_ZSTD];
        compressed
            .extend(neo_primitives::codec::compression::compress_zstd_level(&raw, 3).unwrap());
        for bytes in [raw, compressed] {
            assert_eq!(
                decode_entry_bytes(&bytes).unwrap_err(),
                "state-reads record length overflow"
            );
        }
    }

    #[test]
    fn completed_ranges_validate_the_full_length_and_ignore_inverted_pairs() {
        let mut raw = encode_completed_ranges(&BTreeMap::from([(0, 0), (9, 8), (10, u32::MAX)]));
        let decoded = decode_completed_ranges(&raw).unwrap();
        assert_eq!(decoded, [(0, 0), (10, u32::MAX)]);
        assert!(decoded.capacity() >= 3);
        assert!(
            !completed_range_pairs(&raw)
                .unwrap()
                .any(|(start, end)| start <= 8 && 8 <= end)
        );
        assert!(completed_range_pairs(&raw[..raw.len() - 1]).is_err());
        raw.push(1);
        assert!(completed_range_pairs(&raw).is_err());
    }

    #[test]
    fn snapshot_ranges_require_ordered_coalesced_intervals_ending_at_tip() {
        let check = |pairs: &[(u32, u32)], tip| {
            let mut raw = vec![DISK_RANGES_VERSION];
            raw.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
            for (lo, hi) in pairs {
                raw.extend_from_slice(&lo.to_le_bytes());
                raw.extend_from_slice(&hi.to_le_bytes());
            }
            StateReadsService::verify_snapshot_record(DISK_RANGES_KEY, &raw, tip)
        };
        check(&[(0, 0)], 0).unwrap();
        check(&[(2, 3), (7, u32::MAX)], u32::MAX).unwrap();
        for pairs in [
            &[][..],
            &[(0, 4)],
            &[(0, 6)],
            &[(3, 2), (5, 5)],
            &[(3, 3), (0, 5)],
            &[(0, 2), (0, 5)],
            &[(0, 2), (2, 5)],
            &[(0, 2), (3, 5)],
        ] {
            assert!(check(pairs, 5).is_err(), "{pairs:?}");
        }
    }

    #[test]
    fn snapshot_records_validate_height_encoding_and_read_sets() {
        let verify = StateReadsService::verify_snapshot_record;
        let key = disk_key(256);
        let reads = vec![(vec![1], vec![]), (vec![2], vec![4; 512])];
        let raw = encode_entry_bytes_v1(&reads);
        verify(&key, &raw, 256).unwrap();
        verify(&key, &encode_entry_bytes(&reads), 256).unwrap();
        assert!(verify(&key, &raw, 255).is_err());
        assert!(verify(&key[..4], &raw, 256).is_err());
        assert!(verify(b"other", &raw, 256).is_err());
        assert!(verify(&key, &raw[..raw.len() - 1], 256).is_err());
        assert!(verify(&key, &[DISK_VALUE_VERSION_ZSTD], 256).is_err());
        assert!(verify(&key, &encode_entry_bytes(&[]), 256).is_err());
        let mut trailing = raw;
        trailing.push(0);
        assert!(verify(&key, &trailing, 256).is_err());
        for first in [2, 3] {
            let invalid = encode_entry_bytes(&[(vec![first], vec![]), (vec![2], vec![])]);
            assert!(verify(&key, &invalid, 256).is_err());
        }
    }

    #[test]
    fn snapshot_audit_counts_completed_heights_including_empty_blocks_and_skips_gaps() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let service = StateReadsService::default();
        service.set_enabled(true);
        service.set_persistent_store(Arc::clone(&store));
        service.commit_empty_blocks([0, 1]);
        service.commit_blocks([2]); // No collector for this height.
        service
            .commit_range_batch(
                254,
                257,
                vec![
                    (255, vec![(vec![1], vec![2])]),
                    (256, vec![(vec![3], vec![4; 512])]),
                ],
            )
            .unwrap();
        let mut audit = StateReadsSnapshotAudit::default();
        for (key, value) in store
            .snapshot()
            .find(None, neo_storage::SeekDirection::Forward)
        {
            audit.observe(&key, &value, 257).unwrap();
        }
        assert_eq!(
            audit.finish(257).unwrap(),
            StateReadsSnapshotCoverage {
                continuous_from: 254,
                covered_blocks: 6,
                ranges: 2,
            }
        );
        assert!(audit.finish(256).is_err());
        assert!(service.try_get_block(2).is_none());
        assert!(service.try_get_block(257).unwrap().reads.is_empty());
    }

    #[test]
    fn snapshot_audit_accepts_ranges_only_without_expanding_empty_heights() {
        for (start, tip) in [(0, 0), (7, 7), (0, u32::MAX)] {
            let raw = encode_completed_ranges(&BTreeMap::from([(start, tip)]));
            let mut audit = StateReadsSnapshotAudit::default();
            audit.observe(b"R", &raw, tip).unwrap();
            assert_eq!(
                audit.finish(tip).unwrap(),
                StateReadsSnapshotCoverage {
                    continuous_from: start,
                    covered_blocks: u64::from(tip) - u64::from(start) + 1,
                    ranges: 1,
                }
            );
        }
    }

    #[test]
    fn snapshot_audit_rejects_missing_ranges_orphaned_rows_and_reordered_keys() {
        let ranges = encode_completed_ranges(&BTreeMap::from([(2, 3), (6, 7)]));
        let record = encode_entry_bytes(&[(vec![1], vec![2])]);
        let mut missing = StateReadsSnapshotAudit::default();
        assert!(missing.finish(7).is_err());
        assert!(missing.observe(&disk_key(2), &record, 7).is_err());
        let mut stale = StateReadsSnapshotAudit::default();
        assert!(stale.observe(b"R", &ranges, 8).is_err());
        let empty_record = encode_entry_bytes(&[]);
        for (key, value, tip) in [
            (b"R".to_vec(), &ranges, 7),
            (disk_key(1), &record, 7),
            (disk_key(4), &record, 7),
            (disk_key(8), &record, 7),
            (disk_key(7), &record, 8),
            (disk_key(6), &empty_record, 7),
        ] {
            let mut audit = StateReadsSnapshotAudit::default();
            audit.observe(b"R", &ranges, 7).unwrap();
            assert!(audit.observe(&key, value, tip).is_err());
            assert!(audit.finish(7).is_err());
        }
        for duplicate_or_older in [2, 6] {
            let mut audit = StateReadsSnapshotAudit::default();
            audit.observe(b"R", &ranges, 7).unwrap();
            audit.observe(&disk_key(6), &record, 7).unwrap();
            assert!(
                audit
                    .observe(&disk_key(duplicate_or_older), &record, 7)
                    .is_err()
            );
        }
    }

    #[test]
    fn restored_state_reads_bound_the_last_run_without_changing_the_cache() {
        let service = StateReadsService::default();
        let store = Arc::new(MemoryStore::new());
        service.set_enabled(true);
        service.set_persistent_store(store.clone());
        assert!(service.verify_restored_progress(7, 7).is_err());
        service.commit_empty_blocks([0, 1, 7]);
        let revision = service.inner.lock().disk_revision;
        service.verify_restored_progress(7, 7).unwrap();
        // Later blocks may be missing from this best-effort index. The
        // original import itself still needs to have completed.
        service.verify_restored_progress(7, 9).unwrap();
        assert!(service.verify_restored_progress(8, 9).is_err());
        assert!(service.verify_restored_progress(6, 6).is_err());
        assert!(service.reload_snapshot(9).is_err());
        assert_eq!(service.inner.lock().disk_revision, revision);
        assert!(service.try_get_block(2).is_none());
        assert!(service.try_get_block(7).unwrap().reads.is_empty());

        let record = encode_entry_bytes(&[(vec![1], vec![2])]);
        store.apply_batch(&BTreeMap::from([(disk_key(9), Some(record))]));
        assert!(service.verify_restored_progress(7, 8).is_err());
        store.apply_batch(&BTreeMap::from([(disk_key(9), None)]));
        service.commit_empty_blocks([9]);
        service.verify_restored_progress(7, 9).unwrap();
        assert!(service.try_get_block(8).is_none());

        service.set_config(StateReadsConfig {
            retention_blocks: Some(2),
            ..Default::default()
        });
        service.commit_empty_blocks([10]);
        service.verify_restored_progress(7, 10).unwrap();
        assert!(service.try_get_block(7).is_none());
    }

    #[test]
    fn reload_snapshot_replaces_cached_ranges_and_rejects_orphaned_records() {
        let service = StateReadsService::default();
        service.set_enabled(true);
        assert!(service.persistent_store().is_none());
        assert!(service.reload_snapshot(7).is_err());
        let store = Arc::new(MemoryStore::new());
        service.set_persistent_store(store.clone());
        let exported: Arc<dyn Store> = store.clone();
        assert!(Arc::ptr_eq(&service.persistent_store().unwrap(), &exported));
        assert!(service.reload_snapshot(7).is_err());
        service.commit_empty_blocks([0, 1, 7]);
        service.begin_block(8);
        store.apply_batch(&BTreeMap::from([(DISK_RANGES_KEY.to_vec(), Some(vec![1]))]));
        assert!(service.reload_snapshot(7).is_err());
        assert_eq!(service.contiguous_completed_height(), Some(1));
        let ranges = encode_completed_ranges(&BTreeMap::from([(2, 3), (6, 7)]));
        let reads = vec![(vec![1], vec![2])];
        let record = encode_entry_bytes(&reads);
        store.apply_batch(&BTreeMap::from([
            (DISK_RANGES_KEY.to_vec(), Some(ranges)),
            (disk_key(7), Some(record.clone())),
        ]));
        for height in [1, 4, 8] {
            store.apply_batch(&BTreeMap::from([(disk_key(height), Some(record.clone()))]));
            assert!(service.reload_snapshot(7).is_err());
            assert_eq!(service.contiguous_completed_height(), Some(1));
            store.apply_batch(&BTreeMap::from([(disk_key(height), None)]));
        }
        service.set_enabled(false);
        assert!(service.reload_snapshot(7).is_err());
        service.set_enabled(true);
        service.reload_snapshot(7).unwrap();
        assert_eq!(service.contiguous_completed_height(), None);
        assert_eq!(service.inner.lock().committed_bytes, 0);
        assert!(service.get_block(1).is_none());
        assert!(service.get_block(2).unwrap().reads.is_empty());
        assert!(service.get_block(4).is_none());
        assert_eq!(service.get_block(7).unwrap().reads, reads);
        service.commit_blocks([8]);
        assert!(service.get_block(8).is_none());
        service.reset_all().unwrap();
        assert!(service.get_block(7).is_none());
    }

    #[test]
    fn reload_snapshot_prevents_rewarming_from_a_previous_disk_revision() {
        let store = Arc::new(MemoryStore::new());
        let service = StateReadsService::default();
        service.set_persistent_store(store.clone());
        service.set_enabled(true);
        service
            .commit_range_batch(0, 7, vec![(7, vec![(vec![1], vec![2])])])
            .unwrap();
        let stale = service.get_block_with(7, |disk| {
            let before = disk.snapshot();
            store.apply_batch(&BTreeMap::from([(disk_key(7), None)]));
            service.reload_snapshot(7).unwrap();
            Some(before)
        });
        assert_eq!(stale.unwrap().reads.len(), 1);
        assert!(service.get_block(7).unwrap().reads.is_empty());
    }

    #[test]
    fn concurrent_publication_cannot_rewarm_a_replaced_block_or_invent_an_empty_one() {
        for existing in [false, true] {
            let store = Arc::new(MemoryStore::new());
            let service = Arc::new(StateReadsService::default());
            service.set_persistent_store(store.clone());
            if existing {
                service
                    .commit_range_batch(7, 7, vec![(7, vec![(vec![1], vec![2])])])
                    .unwrap();
            }
            let weak = Arc::downgrade(&service);
            let once = AtomicBool::new(false);
            store.on_new_snapshot(Box::new(move |_, _| {
                if !once.swap(true, Ordering::Relaxed) {
                    weak.upgrade()
                        .unwrap()
                        .commit_range_batch(7, 7, vec![(7, vec![(vec![1], vec![3])])])
                        .unwrap();
                }
            }));
            let original = service.try_get_block(7);
            if existing {
                assert_eq!(original.unwrap().reads, vec![(vec![1], vec![2])]);
            } else {
                assert!(original.is_none());
            }
            assert_eq!(
                service.get_block(7).unwrap().reads,
                vec![(vec![1], vec![3])]
            );
        }
    }

    fn disk_service(store: &Arc<dyn Store>) -> StateReadsService {
        let service = StateReadsService::default();
        service.set_enabled(true);
        service.set_persistent_store(store.clone());
        service
    }

    #[test]
    fn range_replay_replaces_cached_and_sparse_disk_records_including_empty_ends() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let service = disk_service(&store);
        let old = vec![(vec![1], vec![2])];
        let new = vec![(vec![1], vec![3])];
        let max = u32::MAX;
        service
            .commit_range_batch(
                0,
                max,
                [0, 2, 8, max - 1, max]
                    .map(|height| (height, old.clone()))
                    .into(),
            )
            .unwrap();
        // Warm both endpoints. The entire 32-bit range has only five S rows.
        for h in [2, max - 1] {
            assert_eq!(service.try_get_block(h).unwrap().reads, old);
        }
        service
            .commit_range_batch(2, max - 1, vec![(8, new.clone())])
            .unwrap();
        for view in [&service, &disk_service(&store)] {
            for h in [2, 3, max - 1] {
                assert!(
                    view.try_get_block(h).unwrap().reads.is_empty(),
                    "stale S row at {h}"
                );
            }
            assert_eq!(view.try_get_block(8).unwrap().reads, new);
            for h in [0, max] {
                assert_eq!(view.try_get_block(h).unwrap().reads, old);
            }
            view.verify_restored_progress(max, max).unwrap();
        }
        service.commit_range_batch(0, 0, vec![]).unwrap();
        service
            .commit_range_batch(max, max, vec![(max, vec![])])
            .unwrap();
        for h in [0, max] {
            assert!(
                disk_service(&store)
                    .try_get_block(h)
                    .unwrap()
                    .reads
                    .is_empty()
            );
        }
    }

    #[cfg(feature = "mdbx")]
    #[test]
    fn mdbx_replay_replaces_multiple_pages_without_changing_adjacent_rows() {
        use neo_storage::persistence::{
            StoreProvider,
            providers::{MdbxConfig, MdbxStoreProvider},
            storage::StorageConfig,
        };
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let provider = MdbxStoreProvider::new(MdbxConfig::from_storage_config(StorageConfig {
                path: dir.path().into(),
                ..Default::default()
            }));
            provider.get_store("").unwrap()
        };
        let old = vec![(vec![1], vec![2])];
        let replacement = vec![(vec![3], vec![4])];
        {
            let index = disk_service(&open());
            index
                .commit_range_batch(0, 132, (0..=132).map(|h| (h, old.clone())).collect())
                .unwrap();
            index
                .commit_range_batch(
                    2,
                    130,
                    vec![(32, replacement.clone()), (127, replacement.clone())],
                )
                .unwrap();
            index.commit_empty_blocks([1]);
            index.try_flush_durable().unwrap();
        }
        let index = disk_service(&open());
        index.reload_snapshot(132).unwrap();
        for h in 0..=132 {
            let entry = index.try_get_block(h).unwrap();
            match h {
                0 | 131 | 132 => assert_eq!(entry.reads, old),
                32 | 127 => assert_eq!(entry.reads, replacement),
                _ => assert!(entry.reads.is_empty(), "stale MDBX key at {h}"),
            }
        }
    }

    #[test]
    fn live_empty_updates_replace_earlier_nonempty_reads_on_reopen() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let service = disk_service(&store);
        let old = vec![(vec![1], vec![2])];
        service
            .commit_range_batch(0, 4, (1..=3).map(|h| (h, old.clone())).collect())
            .unwrap();
        service.commit_empty_blocks([1]);
        service.begin_block(3);
        service.commit_blocks([3]);
        for view in [&service, &disk_service(&store)] {
            for h in [1, 3] {
                assert!(
                    view.try_get_block(h).unwrap().reads.is_empty(),
                    "stale read set {h}"
                );
            }
            assert_eq!(view.try_get_block(2).unwrap().reads, old);
        }
    }

    #[test]
    fn out_of_range_replay_rows_cannot_change_other_blocks_or_publish_ranges() {
        for disk in [false, true] {
            let service = StateReadsService::default();
            service.set_enabled(true);
            if disk {
                service.set_persistent_store(Arc::new(MemoryStore::new()));
            }
            let old = vec![(vec![1], vec![2])];
            service
                .commit_range_batch(9, 9, vec![(9, old.clone())])
                .unwrap();
            for heights in [vec![9], vec![13], vec![10, 10], vec![11, 12, 11]] {
                let rows = heights
                    .into_iter()
                    .map(|h| (h, vec![(vec![2], vec![3])]))
                    .collect();
                assert!(service.commit_range_batch(10, 12, rows).is_err());
                assert_eq!(service.try_get_block(9).unwrap().reads, old);
                for h in 10..=13 {
                    assert!(service.try_get_block(h).is_none());
                }
            }
            // Parallel producers may supply nonempty blocks out of order.
            service
                .commit_range_batch(10, 12, vec![(12, old.clone()), (10, old.clone())])
                .unwrap();
            assert_eq!(service.try_get_block(10).unwrap().reads, old);
            assert!(service.try_get_block(11).unwrap().reads.is_empty());
        }
    }

    #[test]
    fn persistent_completed_ranges_avoids_empty_keys_and_reloads_fail_closed() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let service = StateReadsService::new(StateReadsConfig {
            max_cached_blocks: 2,
            max_cached_bytes: usize::MAX,
            retention_blocks: None,
        });
        service.set_persistent_store(Arc::clone(&store));
        service.set_enabled(true);

        service.commit_empty_blocks([0]);
        service
            .commit_range_batch(
                1,
                100,
                vec![(42, vec![(vec![0x70, 1, 0, 0, 0, 0x05], vec![0xDE, 0xAD])])],
            )
            .expect("commit range");

        assert_eq!(service.contiguous_completed_height(), Some(100));

        // Verify disk contains ONLY `b"R"` and the single non-empty height 42.
        let disk_keys: Vec<Vec<u8>> = store
            .snapshot()
            .find(None, neo_storage::SeekDirection::Forward)
            .map(|(k, _)| k)
            .collect();
        assert_eq!(disk_keys.len(), 2);
        assert!(disk_keys.contains(&DISK_RANGES_KEY.to_vec()));
        assert!(disk_keys.contains(&disk_key(42)));

        // Reopen into a fresh service instance (cold RAM cache).
        let reopened = StateReadsService::new(StateReadsConfig {
            max_cached_blocks: 2,
            max_cached_bytes: usize::MAX,
            retention_blocks: None,
        });
        reopened.set_persistent_store(Arc::clone(&store));
        reopened.set_enabled(true);

        assert_eq!(reopened.contiguous_completed_height(), Some(100));
        assert!(reopened.get_block(0).unwrap().reads.is_empty());
        assert!(reopened.get_block(1).unwrap().reads.is_empty());
        assert_eq!(
            reopened.get_block(42).unwrap().reads,
            vec![(vec![0x70, 1, 0, 0, 0, 0x05], vec![0xDE, 0xAD])]
        );
        assert!(reopened.get_block(100).unwrap().reads.is_empty());
        // Fail-closed beyond covered range.
        assert!(reopened.get_block(101).is_none());
    }

    #[test]
    fn zstd_compression_and_retention_window_fail_closed_on_pruned_heights() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let service = StateReadsService::new(StateReadsConfig {
            max_cached_blocks: 4,
            max_cached_bytes: usize::MAX,
            retention_blocks: Some(10),
        });
        service.set_persistent_store(Arc::clone(&store));
        service.set_enabled(true);

        let large_val = vec![0xAB; 1024];
        let encoded = encode_entry_bytes(&[(vec![0x70, 1, 0, 0, 0, 0x01], large_val.clone())]);
        assert_eq!(encoded[0], DISK_VALUE_VERSION_ZSTD);
        assert!(
            encoded.len() < 128,
            "repetitive payload must compress strongly"
        );
        assert_eq!(
            decode_entry_bytes(&encoded).expect("decode zstd"),
            vec![(vec![0x70, 1, 0, 0, 0, 0x01], large_val.clone())]
        );

        service
            .commit_range_batch(
                0,
                25,
                vec![
                    (5, vec![(vec![0x70, 1, 0, 0, 0, 0x01], large_val.clone())]),
                    (20, vec![(vec![0x70, 1, 0, 0, 0, 0x02], large_val.clone())]),
                ],
            )
            .expect("commit range");

        // Tip is 25, window is 10 -> cutoff is 15 (keeps 16..=25, prunes 0..=15).
        assert!(
            service.get_block(0).is_none(),
            "pruned empty height must fail closed"
        );
        assert!(
            service.get_block(5).is_none(),
            "pruned tx height must fail closed"
        );
        assert!(
            service.get_block(15).is_none(),
            "cutoff height must fail closed"
        );
        assert!(
            service
                .get_block(16)
                .expect("retained empty")
                .reads
                .is_empty()
        );
        assert_eq!(
            service.get_block(20).expect("retained tx").reads,
            vec![(vec![0x70, 1, 0, 0, 0, 0x02], large_val)]
        );
        assert!(
            service
                .get_block(25)
                .expect("retained tip")
                .reads
                .is_empty()
        );
    }
}
