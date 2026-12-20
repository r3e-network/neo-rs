//! Sharded hot-key cache for logical storage items.
//!
//! Avoids serializing hot point reads behind a single write-locked LRU by
//! keeping logical `StorageKey` -> `StorageItem` pairs in a fixed number of
//! independently locked shards. A read locks one shard, and a `StorageItem`
//! clone is an `Arc` bump, so a hit performs no deserialization at all.
//!
//! Correctness contract:
//! - Only values read from committed backing state may be inserted. The
//!   [`crate::persistence::PersistenceDataCache`] therefore fills this cache exclusively on
//!   the `store_get` path, never from its write dictionary.
//! - Every write to a cached key invalidates that key, so an entry can never
//!   outlive a value the same execution already replaced.
//! - An overlay clone, which owns speculative writes its parent can never
//!   invalidate, runs without a hot-key cache at all.

use crate::persistence::data_cache::trackable::FastStorageHashBuilder;
use crate::types::{StorageItem, StorageKey};
use lru::LruCache;
use neo_primitives::codec::caching::cache_stats::{CacheCounters, CacheCountersSnapshot};
use parking_lot::Mutex;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Number of independently locked shards.
pub const HOT_KEY_CACHE_SHARDS: usize = 16;

/// Entries retained by each shard in the default configuration.
pub const HOT_KEY_CACHE_SHARD_CAPACITY: usize = 256;

/// Default total entry bound (`HOT_KEY_CACHE_SHARDS * HOT_KEY_CACHE_SHARD_CAPACITY`).
pub const DEFAULT_HOT_KEY_CACHE_CAPACITY: usize =
    HOT_KEY_CACHE_SHARDS * HOT_KEY_CACHE_SHARD_CAPACITY;

/// Observation-only counters for the hot-key cache.
#[derive(Debug, Default)]
pub struct HotKeyCacheStats {
    counters: CacheCounters,
    invalidations: AtomicU64,
}

/// Point-in-time view of the hot-key cache.
///
/// `Default` is the zero snapshot a caller uses when no cache is running, so a
/// missing cache and an idle cache stay distinguishable by the caller's own
/// presence flag rather than by guessed values.
#[derive(Debug, Clone, Copy, Default)]
pub struct HotKeyCacheStatsSnapshot {
    /// Lookups served, missed, and entries dropped for the per-shard bound.
    pub counters: CacheCountersSnapshot,
    /// Entries removed because the key was written in this execution.
    pub invalidations: u64,
    /// Resident entries at snapshot time.
    pub retained_entries: usize,
    /// Effective total entry bound.
    pub capacity: usize,
    /// Effective per-shard entry bound.
    pub shard_capacity: usize,
    /// Number of shards in use.
    pub shards: usize,
}

impl HotKeyCacheStatsSnapshot {
    /// Fraction of lookups served from the cache.
    pub fn hit_rate(&self) -> f64 {
        self.counters.hit_rate()
    }
}

/// Bounded, sharded LRU of committed storage items.
pub struct HotKeyCache {
    shards: Box<[Mutex<LruCache<StorageKey, StorageItem, FastStorageHashBuilder>>]>,
    stats: HotKeyCacheStats,
    retained_entries: AtomicUsize,
    generation: std::sync::atomic::AtomicU64,
    capacity: usize,
    shard_capacity: usize,
}

impl std::fmt::Debug for HotKeyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotKeyCache")
            .field("shards", &self.shards.len())
            .field("capacity", &self.capacity)
            .field("shard_capacity", &self.shard_capacity)
            .field(
                "retained_entries",
                &self.retained_entries.load(Ordering::Relaxed),
            )
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl Default for HotKeyCache {
    fn default() -> Self {
        Self::new(DEFAULT_HOT_KEY_CACHE_CAPACITY, HOT_KEY_CACHE_SHARDS)
    }
}

impl HotKeyCache {
    /// Creates a cache bounded to `capacity` entries spread over at most
    /// `shard_count` shards.
    ///
    /// The shard count is clamped to the entry bound and the per-shard bound is
    /// rounded down, so `effective_capacity <= capacity` holds for every input,
    /// including tiny bounds used by tests.
    pub fn new(capacity: usize, shard_count: usize) -> Self {
        let capacity = capacity.max(1);
        let shard_count = shard_count.clamp(1, capacity);
        let shard_capacity = (capacity / shard_count).max(1);
        let shards = (0..shard_count)
            .map(|_| {
                Mutex::new(LruCache::with_hasher(
                    NonZeroUsize::new(shard_capacity).expect("shard capacity is at least one"),
                    FastStorageHashBuilder,
                ))
            })
            .collect::<Vec<_>>();
        Self {
            shards: shards.into_boxed_slice(),
            stats: HotKeyCacheStats::default(),
            retained_entries: AtomicUsize::new(0),
            generation: std::sync::atomic::AtomicU64::new(0),
            capacity: shard_capacity * shard_count,
            shard_capacity,
        }
    }

    /// Ensures the cache is scoped to `generation`, clearing all shards when
    /// the backing store's committed state generation advances.
    pub fn ensure_generation(&self, generation: u64) {
        let current = self.generation.load(Ordering::Acquire);
        if current == generation {
            return;
        }
        if self
            .generation
            .compare_exchange(current, generation, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            for shard in &self.shards {
                shard.lock().clear();
            }
            self.retained_entries.store(0, Ordering::Release);
        }
    }

    /// Looks a committed item up, promoting it inside its shard.
    pub fn get(&self, key: &StorageKey) -> Option<StorageItem> {
        if self.retained_entries.load(Ordering::Acquire) == 0 {
            self.stats.counters.record_miss();
            return None;
        }
        let mut shard = self.shards[self.shard_index(key)].lock();
        match shard.get(key) {
            Some(item) => {
                let item = item.clone();
                drop(shard);
                self.stats.counters.record_hit();
                Some(item)
            }
            None => {
                drop(shard);
                self.stats.counters.record_miss();
                None
            }
        }
    }

    /// Retains a committed item read from backing storage.
    pub fn insert(&self, key: StorageKey, item: StorageItem) {
        let mut shard = self.shards[self.shard_index(&key)].lock();
        let displaced = shard.push(key, item);
        drop(shard);
        if displaced.is_some() {
            self.stats.counters.record_eviction();
        } else {
            self.retained_entries.fetch_add(1, Ordering::Release);
        }
    }

    /// Drops a key because the current execution wrote it.
    pub fn invalidate(&self, key: &StorageKey) {
        if self.retained_entries.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut shard = self.shards[self.shard_index(key)].lock();
        let removed = shard.pop(key);
        drop(shard);
        if removed.is_some() {
            self.decrement_retained();
            self.stats.invalidations.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Drops every retained entry.
    pub fn clear(&self) {
        for shard in self.shards.iter() {
            shard.lock().clear();
        }
        self.retained_entries.store(0, Ordering::Relaxed);
    }

    /// Number of retained entries.
    pub fn len(&self) -> usize {
        self.retained_entries.load(Ordering::Relaxed)
    }

    /// Returns true when no entry is retained.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Effective total entry bound.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Effective per-shard entry bound.
    pub fn shard_capacity(&self) -> usize {
        self.shard_capacity
    }

    /// Returns a snapshot of the cache telemetry.
    pub fn stats_snapshot(&self) -> HotKeyCacheStatsSnapshot {
        HotKeyCacheStatsSnapshot {
            counters: self.stats.counters.snapshot(),
            invalidations: self.stats.invalidations.load(Ordering::Relaxed),
            retained_entries: self.len(),
            capacity: self.capacity,
            shard_capacity: self.shard_capacity,
            shards: self.shards.len(),
        }
    }

    #[inline]
    fn shard_index(&self, key: &StorageKey) -> usize {
        let h = key.with_serialized_bytes(xxhash_rust::xxh3::xxh3_64) as usize;
        if self.shards.len().is_power_of_two() {
            h & (self.shards.len() - 1)
        } else {
            h % self.shards.len()
        }
    }

    #[inline]
    fn decrement_retained(&self) {
        let _ = self
            .retained_entries
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(current.saturating_sub(1))
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(suffix: u16) -> StorageKey {
        StorageKey::new(7, suffix.to_le_bytes().to_vec())
    }

    fn item(value: u8) -> StorageItem {
        StorageItem::from_bytes(vec![value])
    }

    #[test]
    fn repeated_reads_hit_after_the_first_fill() {
        let cache = HotKeyCache::new(64, 4);
        assert!(cache.get(&key(1)).is_none());

        cache.insert(key(1), item(0xaa));

        let first = cache.get(&key(1)).expect("value is retained");
        let second = cache.get(&key(1)).expect("value is retained");
        assert_eq!(first.value_bytes().as_ref(), &[0xaa]);
        assert_eq!(second.value_bytes().as_ref(), &[0xaa]);

        let stats = cache.stats_snapshot();
        assert_eq!(stats.counters.hits, 2);
        assert_eq!(stats.counters.misses, 1);
        assert_eq!(stats.retained_entries, 1);
    }

    #[test]
    fn entry_bound_never_exceeds_capacity() {
        let cache = HotKeyCache::new(64, 8);
        assert_eq!(cache.capacity(), 64);

        for suffix in 0..512u16 {
            cache.insert(key(suffix), item(0x01));
        }

        assert!(
            cache.len() <= 64,
            "retained {} entries for a 64 entry bound",
            cache.len()
        );
        let stats = cache.stats_snapshot();
        assert_eq!(stats.capacity, 64);
        assert_eq!(stats.retained_entries, cache.len());
        assert!(stats.counters.evictions >= 512 - 64);
    }

    #[test]
    fn tiny_capacity_keeps_a_hard_bound() {
        let cache = HotKeyCache::new(3, 16);
        for suffix in 0..32u16 {
            cache.insert(key(suffix), item(0x02));
        }
        assert!(cache.capacity() <= 3);
        assert!(cache.len() <= 3);
    }

    #[test]
    fn invalidate_drops_the_value_and_counts_one_removal() {
        let cache = HotKeyCache::new(16, 4);
        cache.insert(key(9), item(0x11));

        cache.invalidate(&key(9));

        assert!(cache.get(&key(9)).is_none());
        assert!(cache.is_empty());
        assert_eq!(cache.stats_snapshot().invalidations, 1);
    }

    #[test]
    fn invalidate_of_an_absent_key_is_not_counted() {
        let cache = HotKeyCache::new(16, 4);
        cache.invalidate(&key(1234));
        let stats = cache.stats_snapshot();
        assert_eq!(stats.invalidations, 0);
        assert_eq!(stats.retained_entries, 0);
    }

    #[test]
    fn clear_empties_every_shard() {
        let cache = HotKeyCache::new(64, 4);
        for suffix in 0..64u16 {
            cache.insert(key(suffix), item(0x03));
        }
        assert!(!cache.is_empty());

        cache.clear();

        assert!(cache.is_empty());
        assert_eq!(cache.stats_snapshot().retained_entries, 0);
    }

    #[test]
    fn shards_are_addressed_by_the_key_hash() {
        let cache = HotKeyCache::new(64, 8);
        let mut used = std::collections::HashSet::new();
        for suffix in 0..64u16 {
            used.insert(cache.shard_index(&key(suffix)));
        }
        assert!(
            used.len() > 1,
            "all keys landed in {used:?}; sharding would not reduce contention"
        );
    }
}
