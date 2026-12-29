use crate::types::{StorageItem, StorageKey};
use hashbrown::{HashMap, HashTable};
use parking_lot::RwLock;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use thiserror::Error;

/// Represents an entry in the cache with tracking state.
///
/// Used by [`PersistenceDataCache`](super::PersistenceDataCache) to track the state of each entry
/// for efficient commit operations.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TrackableEntry<T> {
    /// The storage item data.
    pub item: T,
    /// The tracking state of this entry.
    pub state: crate::types::TrackState,
}

/// Storage-item trackable entry used by [`PersistenceDataCache`](super::PersistenceDataCache).
pub type Trackable = TrackableEntry<StorageItem>;

impl<T> TrackableEntry<T> {
    /// Creates a new trackable entry.
    #[must_use]
    pub const fn new(item: T, state: crate::types::TrackState) -> Self {
        Self { item, state }
    }

    /// Creates a trackable entry with `TrackState::None`.
    #[must_use]
    pub fn unchanged(item: T) -> Self {
        Self::new(item, crate::types::TrackState::None)
    }

    /// Creates a trackable entry with `TrackState::Added`.
    #[must_use]
    pub fn added(item: T) -> Self {
        Self::new(item, crate::types::TrackState::Added)
    }

    /// Creates a trackable entry with `TrackState::Changed`.
    #[must_use]
    pub fn changed(item: T) -> Self {
        Self::new(item, crate::types::TrackState::Changed)
    }

    /// Returns whether this entry has been modified (added, changed, or deleted).
    #[must_use]
    pub const fn is_modified(&self) -> bool {
        matches!(
            self.state,
            crate::types::TrackState::Added
                | crate::types::TrackState::Changed
                | crate::types::TrackState::Deleted
        )
    }

    /// Returns whether this entry should be persisted on commit.
    #[must_use]
    pub const fn should_persist(&self) -> bool {
        matches!(
            self.state,
            crate::types::TrackState::Added | crate::types::TrackState::Changed
        )
    }

    /// Returns whether this entry should be removed on commit.
    #[must_use]
    pub const fn should_delete(&self) -> bool {
        matches!(self.state, crate::types::TrackState::Deleted)
    }
}

impl<T: Default> TrackableEntry<T> {
    /// Creates a trackable entry with `TrackState::Deleted`.
    #[must_use]
    pub fn deleted() -> Self {
        Self::new(T::default(), crate::types::TrackState::Deleted)
    }
}

impl<T: fmt::Debug> fmt::Debug for TrackableEntry<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Trackable")
            .field("item", &self.item)
            .field("state", &self.state)
            .finish()
    }
}

/// Shared mutable storage-item cell used by [`crate::persistence::PersistenceDataCache::find_live_items`]
/// so [`StorageIterator`](crate) mirrors C# `DataCache.Seek` live `Trackable.Item` references.
pub type LiveStorageItem = Arc<RwLock<StorageItem>>;

/// Wraps a [`StorageItem`] in a [`LiveStorageItem`] cell.
#[inline]
#[must_use]
pub fn live_storage_item(item: StorageItem) -> LiveStorageItem {
    Arc::new(RwLock::new(item))
}

/// Storage item yielded by [`crate::persistence::PersistenceDataCache::capture_live_overlay_snapshot`]
/// and paged iterators.
///
/// Innermost tracked cache entries expose a shared [`LiveStorageItem`] so subsequent
/// in-place `Put` mutations remain visible to open iterators (C# `DataCache.Seek` parity).
/// Ancestor layers, staged raw arenas, and backing-store rows are immutable clones and
/// avoid allocating an orphan `Arc<RwLock<StorageItem>>`.
#[derive(Clone, Debug)]
pub enum OverlayStorageItem {
    /// Live mutable cell shared with the active overlay dictionary.
    Live(LiveStorageItem),
    /// Immutable owned storage item snapshot (zero lock/Arc overhead).
    Owned(StorageItem),
}

impl OverlayStorageItem {
    /// Borrows the raw storage value bytes without unnecessary cloning or locking.
    #[inline]
    pub fn with_value_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        match self {
            Self::Live(cell) => {
                let guard = cell.read();
                f(guard.value_bytes().as_ref())
            }
            Self::Owned(item) => f(item.value_bytes().as_ref()),
        }
    }

    /// Returns a cloned [`StorageItem`] snapshot of the current value.
    #[inline]
    #[must_use]
    pub fn clone_storage_item(&self) -> StorageItem {
        match self {
            Self::Live(cell) => cell.read().clone(),
            Self::Owned(item) => item.clone(),
        }
    }

    /// Returns an owned copy of the raw value bytes.
    #[inline]
    #[must_use]
    pub fn to_value(&self) -> Vec<u8> {
        match self {
            Self::Live(cell) => cell.read().to_value(),
            Self::Owned(item) => item.to_value(),
        }
    }
}

/// Fast SwissTable hasher mixing integer fields and `xxh3_64_with_seed` byte slices
/// using a per-process random seed so attacker-controlled keys cannot cause HashDoS.
#[derive(Clone, Copy, Default)]
pub(crate) struct FastStorageHashBuilder;

#[inline]
fn process_storage_hash_seed() -> u64 {
    use std::hash::BuildHasher as _;
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    })
}

pub(crate) struct FastStorageHasher {
    hash: u64,
    seed: u64,
}

impl Default for FastStorageHasher {
    #[inline]
    fn default() -> Self {
        let seed = process_storage_hash_seed();
        Self { hash: seed, seed }
    }
}

impl FastStorageHasher {
    #[inline]
    fn mix(&mut self, value: u64) {
        self.hash = self
            .hash
            .rotate_left(13)
            .wrapping_add(value)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl Hasher for FastStorageHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut x = self.hash;
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.mix(xxhash_rust::xxh3::xxh3_64_with_seed(bytes, self.seed));
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.mix(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.mix(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.mix(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.mix(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.mix(i as u64);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.mix(i as u64);
    }

    #[inline]
    fn write_isize(&mut self, i: isize) {
        self.mix(i as u64);
    }
}

impl BuildHasher for FastStorageHashBuilder {
    type Hasher = FastStorageHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastStorageHasher::default()
    }
}

/// Flat contiguous byte arena for staged raw `(key, value)` writes.
///
/// Replaces `Vec<(Vec<u8>, Vec<u8>)>` so staging thousands of MPT nodes or raw
/// ledger/state-root records incurs ~1 contiguous buffer growth instead of
/// thousands of separate heap allocations and frees.
#[derive(Clone, Debug, Default)]
pub struct RawWriteArena {
    bytes: Vec<u8>,
    /// `(key_start, val_start, val_end)` byte offsets into `bytes`.
    spans: Vec<(usize, usize, usize)>,
}

impl RawWriteArena {
    /// Creates an empty raw write arena.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bytes: Vec::new(),
            spans: Vec::new(),
        }
    }

    /// Number of staged `(key, value)` pairs.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    /// Total key + value payload bytes staged in this arena.
    #[inline]
    #[must_use]
    pub fn total_payload_bytes(&self) -> usize {
        self.bytes.len()
    }

    /// Returns `true` when no pairs are staged.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Clears staged pairs while retaining backing buffer capacities.
    #[inline]
    pub fn clear(&mut self) {
        self.bytes.clear();
        self.spans.clear();
    }

    /// Truncates staged pairs back to `len`, discarding trailing spans and bytes.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        if len < self.spans.len() {
            let byte_len = self.spans[len].0;
            self.spans.truncate(len);
            self.bytes.truncate(byte_len);
        }
    }

    /// Removes all staged spans matching `raw_key`, returning `true` if any were removed.
    pub(crate) fn remove_key(&mut self, raw_key: &[u8]) -> bool {
        let before = self.spans.len();
        let bytes = &self.bytes;
        self.spans.retain(|&(ks, vs, _)| &bytes[ks..vs] != raw_key);
        let removed = self.spans.len() != before;
        if self.spans.is_empty() {
            self.bytes.clear();
        }
        removed
    }

    /// Reserves space for additional entries and approximate total bytes.
    #[inline]
    pub fn reserve(&mut self, additional_entries: usize, additional_bytes: usize) {
        self.spans.reserve(additional_entries);
        self.bytes.reserve(additional_bytes);
    }

    /// Appends one `(key, value)` pair by copying directly into the contiguous arena.
    #[inline]
    pub fn push(&mut self, key: &[u8], value: &[u8]) {
        let key_start = self.bytes.len();
        self.bytes.extend_from_slice(key);
        let val_start = self.bytes.len();
        self.bytes.extend_from_slice(value);
        let val_end = self.bytes.len();
        self.spans.push((key_start, val_start, val_end));
    }

    /// Appends every entry from `other` with a single contiguous byte copy.
    pub fn append_arena(&mut self, other: &Self) {
        if other.spans.is_empty() {
            return;
        }
        let base = self.bytes.len();
        self.bytes.extend_from_slice(&other.bytes);
        self.spans.reserve(other.spans.len());
        for &(k, v, e) in &other.spans {
            self.spans.push((base + k, base + v, base + e));
        }
    }

    /// Returns the borrowed key slice at index `idx`.
    #[inline]
    pub(crate) fn get_key(&self, idx: usize) -> &[u8] {
        let (k, v, _) = self.spans[idx];
        &self.bytes[k..v]
    }

    /// Returns the borrowed value slice at index `idx`.
    #[inline]
    pub(crate) fn get_value(&self, idx: usize) -> &[u8] {
        let (_, v, e) = self.spans[idx];
        &self.bytes[v..e]
    }

    /// Iterates borrowed `(key, value)` slices in insertion order.
    #[inline]
    pub fn iter(
        &self,
    ) -> impl ExactSizeIterator<Item = (&[u8], &[u8])> + DoubleEndedIterator + Clone + '_ {
        self.spans
            .iter()
            .map(|&(k, v, e)| (&self.bytes[k..v], &self.bytes[v..e]))
    }

    /// Materializes owned `(Vec<u8>, Vec<u8>)` pairs for fallback backends.
    #[must_use]
    pub fn to_owned_pairs(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut out = Vec::with_capacity(self.spans.len());
        for (k, v) in self.iter() {
            out.push((k.to_vec(), v.to_vec()));
        }
        out
    }
}

const RAW_INDEX_OWNED_BIT: u32 = 1 << 31;
const RAW_INDEX_MASK: u32 = !RAW_INDEX_OWNED_BIT;
/// Below this combined entry count, linear reverse scan beats hash-table setup.
const RAW_INDEX_LINEAR_THRESHOLD: usize = 16;

/// Lazy incremental O(1) lookup index over `bulk_raw_writes` + `owned_raw_writes`.
///
/// Stores only 4-byte tagged indices into the append-only raw buffers (zero key
/// duplication) and pays zero cost on write-only paths that never probe staged
/// bulk raw entries before commit.
#[derive(Debug, Default)]
pub(crate) struct RawWriteIndex {
    indexed_bulk_len: usize,
    indexed_owned_len: usize,
    table: HashTable<u32>,
}

impl RawWriteIndex {
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.indexed_bulk_len = 0;
        self.indexed_owned_len = 0;
        if !self.table.is_empty() {
            self.table.clear();
        }
    }

    #[inline]
    fn entry_key<'a>(
        bulk: &'a RawWriteArena,
        owned: &'a [(Vec<u8>, Vec<u8>)],
        tag: u32,
    ) -> &'a [u8] {
        if (tag & RAW_INDEX_OWNED_BIT) != 0 {
            owned[(tag & RAW_INDEX_MASK) as usize].0.as_slice()
        } else {
            bulk.get_key((tag & RAW_INDEX_MASK) as usize)
        }
    }

    #[inline]
    fn entry_value<'a>(
        bulk: &'a RawWriteArena,
        owned: &'a [(Vec<u8>, Vec<u8>)],
        tag: u32,
    ) -> &'a [u8] {
        if (tag & RAW_INDEX_OWNED_BIT) != 0 {
            owned[(tag & RAW_INDEX_MASK) as usize].1.as_slice()
        } else {
            bulk.get_value((tag & RAW_INDEX_MASK) as usize)
        }
    }

    #[inline]
    fn hash_raw_key(raw_key: &[u8], seed: u64) -> u64 {
        xxhash_rust::xxh3::xxh3_64_with_seed(raw_key, seed)
    }

    #[inline]
    fn is_up_to_date(&self, bulk_len: usize, owned_len: usize) -> bool {
        self.indexed_bulk_len == bulk_len && self.indexed_owned_len == owned_len
    }

    fn sync(&mut self, bulk: &RawWriteArena, owned: &[(Vec<u8>, Vec<u8>)]) {
        let bulk_len = bulk.len();
        let owned_len = owned.len();
        if self.indexed_bulk_len > bulk_len || self.indexed_owned_len > owned_len {
            self.clear();
        }
        let seed = process_storage_hash_seed();
        let new_entries = (bulk_len - self.indexed_bulk_len) + (owned_len - self.indexed_owned_len);
        if new_entries == 0 {
            return;
        }
        self.table.reserve(new_entries, |&tag| {
            Self::hash_raw_key(Self::entry_key(bulk, owned, tag), seed)
        });

        for i in self.indexed_bulk_len..bulk_len {
            let key = bulk.get_key(i);
            let hash = Self::hash_raw_key(key, seed);
            let new_tag = i as u32;
            if let Some(slot) = self
                .table
                .find_mut(hash, |&tag| Self::entry_key(bulk, owned, tag) == key)
            {
                // `owned_raw_writes` commits after `bulk_raw_writes`, so never let a bulk
                // write shadow a staged owned write for the same key.
                if (*slot & RAW_INDEX_OWNED_BIT) == 0 {
                    *slot = new_tag;
                }
            } else {
                self.table.insert_unique(hash, new_tag, |&tag| {
                    Self::hash_raw_key(Self::entry_key(bulk, owned, tag), seed)
                });
            }
        }
        self.indexed_bulk_len = bulk_len;

        for (offset, (key, _)) in owned[self.indexed_owned_len..].iter().enumerate() {
            let i = self.indexed_owned_len + offset;
            let key_slice = key.as_slice();
            let hash = Self::hash_raw_key(key_slice, seed);
            let new_tag = RAW_INDEX_OWNED_BIT | (i as u32);
            if let Some(slot) = self
                .table
                .find_mut(hash, |&tag| Self::entry_key(bulk, owned, tag) == key_slice)
            {
                *slot = new_tag;
            } else {
                self.table.insert_unique(hash, new_tag, |&tag| {
                    Self::hash_raw_key(Self::entry_key(bulk, owned, tag), seed)
                });
            }
        }
        self.indexed_owned_len = owned_len;
    }

    #[inline]
    fn get<'a>(
        &self,
        bulk: &'a RawWriteArena,
        owned: &'a [(Vec<u8>, Vec<u8>)],
        raw_key: &[u8],
        seed: u64,
    ) -> Option<&'a [u8]> {
        let hash = Self::hash_raw_key(raw_key, seed);
        let &tag = self
            .table
            .find(hash, |&tag| Self::entry_key(bulk, owned, tag) == raw_key)?;
        Some(Self::entry_value(bulk, owned, tag))
    }
}

/// Consolidated shared cache state stored behind a single `Arc` so overlay
/// creation, cloning, and teardown pay 1 atomic/heap allocation instead of 5.
pub(crate) struct SharedCacheState {
    /// Generation of the read mirrors in `inner`, shared by all cache clones.
    pub(crate) observed_generation: AtomicU64,
    /// Lock-free gate tracking whether `inner.dictionary` may contain any entries.
    pub(crate) dictionary_non_empty: AtomicBool,
    /// Lock-free bitmask tracking which `STATE_ROOT_STORAGE_ID` prefix bytes are staged
    /// in `bulk_raw_writes` / `owned_raw_writes`.
    pub(crate) bulk_raw_prefix_mask: AtomicU64,
    /// Lock-free bitmask tracking prefix bits staged in `singleton_raw_writes`.
    pub(crate) singleton_raw_prefix_mask: AtomicU64,
    /// Lock-free bitmask of negative native contract IDs (-1..-32) with pending writes.
    pub(crate) pending_native_writes_mask: AtomicU32,
    /// Read mirrors retained from overlay writes, not from the pinned snapshot.
    /// These affect view reuse even though there is nothing left to commit.
    pub(crate) overlay_mirrors_mask: AtomicU64,
    /// Protected dictionary, live cells, and staged raw buffers.
    pub(crate) inner: RwLock<InnerState>,
}

impl SharedCacheState {
    #[inline]
    pub(crate) fn new(generation: u64) -> Self {
        Self {
            observed_generation: AtomicU64::new(generation),
            dictionary_non_empty: AtomicBool::new(false),
            bulk_raw_prefix_mask: AtomicU64::new(0),
            singleton_raw_prefix_mask: AtomicU64::new(0),
            pending_native_writes_mask: AtomicU32::new(0),
            overlay_mirrors_mask: AtomicU64::new(0),
            inner: RwLock::new(InnerState::new()),
        }
    }

    #[inline]
    pub(crate) fn from_parts(
        inner: InnerState,
        generation: u64,
        dictionary_non_empty: bool,
        bulk_raw_prefix_mask: u64,
        singleton_raw_prefix_mask: u64,
        pending_native_writes_mask: u32,
        overlay_mirrors_mask: u64,
    ) -> Self {
        Self {
            observed_generation: AtomicU64::new(generation),
            dictionary_non_empty: AtomicBool::new(dictionary_non_empty),
            bulk_raw_prefix_mask: AtomicU64::new(bulk_raw_prefix_mask),
            singleton_raw_prefix_mask: AtomicU64::new(singleton_raw_prefix_mask),
            pending_native_writes_mask: AtomicU32::new(pending_native_writes_mask),
            overlay_mirrors_mask: AtomicU64::new(overlay_mirrors_mask),
            inner: RwLock::new(inner),
        }
    }

    /// Called under the dictionary write lock or with exclusive ownership.
    #[inline]
    pub(crate) fn clear_dictionary_flags(&self) {
        self.dictionary_non_empty.store(false, Ordering::Release);
        self.pending_native_writes_mask.store(0, Ordering::Release);
        self.overlay_mirrors_mask.store(0, Ordering::Release);
    }
}

/// Internal state protected by RwLock for thread-safe Copy-on-Write
pub(crate) struct InnerState {
    pub(crate) dictionary: HashMap<StorageKey, Trackable, FastStorageHashBuilder>,
    pub(crate) live_cells: HashMap<StorageKey, LiveStorageItem, FastStorageHashBuilder>,
    /// Pre-serialized raw `(key, value)` writes that bypass `StorageKey`/`StorageItem`
    /// and `HashMap` indexing (used for slice-backed MPT full-state nodes & state roots).
    pub(crate) bulk_raw_writes: RawWriteArena,
    /// Pre-serialized owned raw `(key, value)` puts moved directly without copying into
    /// `RawWriteArena` (used by `stage_commit_only_raw_writes*` and `stage_bulk_raw_writes*`).
    pub(crate) owned_raw_writes: Vec<(Vec<u8>, Vec<u8>)>,
    /// Coalesced singleton raw `(key, value)` puts (typically 0..2 entries such as
    /// `PREFIX_LOCAL_ROOT_INDEX`) kept separate from `bulk_raw_writes` so dedup and
    /// child-to-parent merges remain O(1) even across multi-thousand-entry batches.
    pub(crate) singleton_raw_writes: Vec<(Vec<u8>, Vec<u8>)>,
    /// Lazy O(1) lookup index over `bulk_raw_writes` + `owned_raw_writes`.
    pub(crate) raw_write_index: RwLock<RawWriteIndex>,
    /// Bitmask of `STATE_ROOT_STORAGE_ID` (`i32::MIN`) prefix bytes present in `dictionary`.
    pub(crate) state_root_dict_prefix_mask: u64,
}

impl InnerState {
    pub(crate) fn new() -> Self {
        Self {
            dictionary: HashMap::with_hasher(FastStorageHashBuilder),
            live_cells: HashMap::with_hasher(FastStorageHashBuilder),
            bulk_raw_writes: RawWriteArena::new(),
            owned_raw_writes: Vec::new(),
            singleton_raw_writes: Vec::new(),
            raw_write_index: RwLock::new(RawWriteIndex::default()),
            state_root_dict_prefix_mask: 0,
        }
    }

    #[inline]
    fn can_use_raw_write_index(&self) -> bool {
        let bulk_len = self.bulk_raw_writes.len();
        let owned_len = self.owned_raw_writes.len();
        bulk_len.saturating_add(owned_len) > RAW_INDEX_LINEAR_THRESHOLD
            && bulk_len < (RAW_INDEX_OWNED_BIT as usize)
            && owned_len < (RAW_INDEX_OWNED_BIT as usize)
    }

    #[inline]
    fn lookup_bulk_or_owned_linear(&self, raw_key: &[u8]) -> Option<&[u8]> {
        if !self.owned_raw_writes.is_empty()
            && let Some((_, value)) = self
                .owned_raw_writes
                .iter()
                .rev()
                .find(|(candidate, _)| candidate.as_slice() == raw_key)
        {
            return Some(value.as_slice());
        }
        self.bulk_raw_writes
            .iter()
            .rev()
            .find(|(candidate, _)| *candidate == raw_key)
            .map(|(_, value)| value)
    }

    #[inline]
    pub(crate) fn has_raw_key(&self, raw_key: &[u8]) -> bool {
        self.singleton_raw_writes
            .iter()
            .any(|(k, _)| k.as_slice() == raw_key)
            || self.lookup_bulk_or_owned_raw(raw_key).is_some()
    }

    pub(crate) fn evict_raw_key(&mut self, raw_key: &[u8]) -> bool {
        let mut evicted = false;
        if !self.singleton_raw_writes.is_empty() {
            let before = self.singleton_raw_writes.len();
            self.singleton_raw_writes
                .retain(|(k, _)| k.as_slice() != raw_key);
            evicted |= self.singleton_raw_writes.len() != before;
        }
        if !self.owned_raw_writes.is_empty() {
            let before = self.owned_raw_writes.len();
            self.owned_raw_writes
                .retain(|(k, _)| k.as_slice() != raw_key);
            evicted |= self.owned_raw_writes.len() != before;
        }
        if !self.bulk_raw_writes.is_empty() {
            evicted |= self.bulk_raw_writes.remove_key(raw_key);
        }
        if evicted {
            self.raw_write_index.get_mut().clear();
        }
        evicted
    }

    /// Looks up a single uncommitted raw key in `owned_raw_writes` / `bulk_raw_writes`
    /// in O(1) amortized time once more than `RAW_INDEX_LINEAR_THRESHOLD` writes are staged.
    #[inline]
    pub(crate) fn lookup_bulk_or_owned_raw(&self, raw_key: &[u8]) -> Option<&[u8]> {
        if self.bulk_raw_writes.is_empty() && self.owned_raw_writes.is_empty() {
            return None;
        }
        if !self.can_use_raw_write_index() {
            return self.lookup_bulk_or_owned_linear(raw_key);
        }
        let bulk_len = self.bulk_raw_writes.len();
        let owned_len = self.owned_raw_writes.len();
        let seed = process_storage_hash_seed();
        {
            let index = self.raw_write_index.read();
            if index.is_up_to_date(bulk_len, owned_len) {
                return index.get(&self.bulk_raw_writes, &self.owned_raw_writes, raw_key, seed);
            }
        }
        let mut index = self.raw_write_index.write();
        if !index.is_up_to_date(bulk_len, owned_len) {
            index.sync(&self.bulk_raw_writes, &self.owned_raw_writes);
        }
        index.get(&self.bulk_raw_writes, &self.owned_raw_writes, raw_key, seed)
    }

    /// Prepares a batch lookup handle over `owned_raw_writes` + `bulk_raw_writes`,
    /// acquiring the lazy `RawWriteIndex` lock at most once for the whole batch.
    #[inline]
    pub(crate) fn bulk_or_owned_raw_lookup(&self) -> RawWriteLookup<'_> {
        if !self.can_use_raw_write_index() {
            return RawWriteLookup::Linear(self);
        }
        let bulk_len = self.bulk_raw_writes.len();
        let owned_len = self.owned_raw_writes.len();
        let seed = process_storage_hash_seed();
        {
            let guard = self.raw_write_index.read();
            if guard.is_up_to_date(bulk_len, owned_len) {
                return RawWriteLookup::Indexed {
                    state: self,
                    guard,
                    seed,
                };
            }
        }
        {
            let mut guard = self.raw_write_index.write();
            if !guard.is_up_to_date(bulk_len, owned_len) {
                guard.sync(&self.bulk_raw_writes, &self.owned_raw_writes);
            }
        }
        let guard = self.raw_write_index.read();
        RawWriteLookup::Indexed {
            state: self,
            guard,
            seed,
        }
    }
}

pub(crate) enum RawWriteLookup<'a> {
    Linear(&'a InnerState),
    Indexed {
        state: &'a InnerState,
        guard: parking_lot::RwLockReadGuard<'a, RawWriteIndex>,
        seed: u64,
    },
}

impl<'a> RawWriteLookup<'a> {
    #[inline]
    pub(crate) fn get(&self, raw_key: &[u8]) -> Option<&'a [u8]> {
        match self {
            Self::Linear(state) => state.lookup_bulk_or_owned_linear(raw_key),
            Self::Indexed { state, guard, seed } => guard.get(
                &state.bulk_raw_writes,
                &state.owned_raw_writes,
                raw_key,
                *seed,
            ),
        }
    }
}

/// Configuration for PersistenceDataCache.
#[derive(Debug, Clone, Copy)]
pub struct DataCacheConfig {
    /// Maximum number of entries in the write cache
    pub max_entries: usize,
    /// Whether reads should be mirrored into the write cache dictionary.
    pub track_reads_in_write_cache: bool,
    /// Enable the sharded hot-key cache for committed storage reads
    pub enable_hot_key_cache: bool,
    /// Total entry bound of the hot-key cache (spread over a fixed shard count)
    pub hot_key_cache_capacity: usize,
}

impl Default for DataCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 100000,
            track_reads_in_write_cache: true,
            enable_hot_key_cache: true,
            hot_key_cache_capacity:
                crate::persistence::hot_key_cache::DEFAULT_HOT_KEY_CACHE_CAPACITY,
        }
    }
}

/// Errors returned by PersistenceDataCache operations.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum DataCacheError {
    /// Mutation was attempted on a read-only cache.
    #[error("cache is read-only")]
    ReadOnly,
    /// Cache entry is in an invalid tracking state for the requested operation.
    #[error("invalid cache state transition: {0}")]
    InvalidState(String),
    /// Committing tracked changes to the backing store failed.
    #[error("unable to commit changes: {0}")]
    CommitFailed(String),
}

/// Result alias for [`PersistenceDataCache`](super::PersistenceDataCache) operations.
pub type DataCacheResult<T = ()> = Result<T, DataCacheError>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TrackState;

    #[test]
    fn trackable_state_transitions_and_helpers() {
        let item = StorageItem::from_bytes(vec![0xAA]);
        let added = Trackable::added(item.clone());
        assert_eq!(added.item, item);
        assert_eq!(added.state, TrackState::Added);
        assert!(added.is_modified());
        assert!(added.should_persist());
        assert!(!added.should_delete());

        let unchanged = Trackable::unchanged(item.clone());
        assert_eq!(unchanged.state, TrackState::None);
        assert!(!unchanged.is_modified());
        assert!(!unchanged.should_persist());

        let changed = Trackable::changed(item);
        assert_eq!(changed.state, TrackState::Changed);
        assert!(changed.is_modified());
        assert!(changed.should_persist());

        let deleted = Trackable::deleted();
        assert_eq!(deleted.state, TrackState::Deleted);
        assert!(deleted.is_modified());
        assert!(deleted.should_delete());
        assert!(!deleted.should_persist());

        let not_found = Trackable::new(StorageItem::default(), TrackState::NotFound);
        assert!(!not_found.is_modified());
        assert!(!not_found.should_persist());
        assert!(!not_found.should_delete());
    }
}
