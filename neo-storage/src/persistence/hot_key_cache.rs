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
use neo_primitives::codec::caching::cache_stats::CacheCountersSnapshot;
use parking_lot::RwLock;
use std::hash::BuildHasher;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Number of independently locked shards.
pub const HOT_KEY_CACHE_SHARDS: usize = 16;

/// Entries retained by each shard in the default configuration.
pub const HOT_KEY_CACHE_SHARD_CAPACITY: usize = 256;

/// Default total entry bound (`HOT_KEY_CACHE_SHARDS * HOT_KEY_CACHE_SHARD_CAPACITY`).
pub const DEFAULT_HOT_KEY_CACHE_CAPACITY: usize =
    HOT_KEY_CACHE_SHARDS * HOT_KEY_CACHE_SHARD_CAPACITY;

/// Observation-only telemetry marker retained for public API compatibility
/// (counters now live per cache-line-aligned shard to avoid cross-core bouncing).
#[derive(Debug, Default)]
pub struct HotKeyCacheStats;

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

/// Cache-line-aligned shard preventing false sharing of lock words and counters
/// across concurrent RPC / Block-STM reader threads.
struct ShardState {
    generation: u64,
    lru: LruCache<StorageKey, StorageItem, FastStorageHashBuilder>,
}

#[repr(align(64))]
struct HotKeyShard {
    state: RwLock<ShardState>,
    generation: AtomicU64,
    len: AtomicUsize,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    invalidations: AtomicU64,
}

impl HotKeyShard {
    fn new(shard_capacity: usize) -> Self {
        Self {
            state: RwLock::new(ShardState {
                generation: 0,
                lru: LruCache::with_hasher(
                    NonZeroUsize::new(shard_capacity).expect("shard capacity is at least one"),
                    FastStorageHashBuilder,
                ),
            }),
            generation: AtomicU64::new(0),
            len: AtomicUsize::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
        }
    }
}

/// Bounded, sharded concurrent LRU of committed storage items.
pub struct HotKeyCache {
    shards: Box<[HotKeyShard]>,
    generation: AtomicU64,
    populated_generation: AtomicU64,
    capacity: usize,
    shard_capacity: usize,
}

impl std::fmt::Debug for HotKeyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotKeyCache")
            .field("shards", &self.shards.len())
            .field("capacity", &self.capacity)
            .field("shard_capacity", &self.shard_capacity)
            .field("retained_entries", &self.len())
            .field("stats", &self.stats_snapshot())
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
            .map(|_| HotKeyShard::new(shard_capacity))
            .collect::<Vec<_>>();
        Self {
            shards: shards.into_boxed_slice(),
            generation: AtomicU64::new(0),
            populated_generation: AtomicU64::new(0),
            capacity: shard_capacity * shard_count,
            shard_capacity,
        }
    }

    /// Ensures the cache is scoped to at least `generation`, invalidating any
    /// shards holding entries from an earlier store generation.
    ///
    /// Strictly monotonic: a lagging reader calling `ensure_generation(old)`
    /// after another thread advanced to `new > old` never rewinds the global
    /// generation or clobbers shards already at `new`.
    pub fn ensure_generation(&self, generation: u64) {
        let mut current = self.generation.load(Ordering::Acquire);
        loop {
            if current >= generation {
                return;
            }
            match self.generation.compare_exchange_weak(
                current,
                generation,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(observed) => current = observed,
            }
        }
    }

    /// Returns the generation this cache is currently scoped to.
    #[must_use]
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Looks a committed item up under a shared reader lock, opportunistically
    /// promoting every 16th hit without blocking concurrent readers.
    pub fn get(&self, key: &StorageKey) -> Option<StorageItem> {
        let target_gen = self.generation.load(Ordering::Acquire);
        let shard = &self.shards[self.shard_index(key)];
        if shard.generation.load(Ordering::Acquire) != target_gen
            || shard.len.load(Ordering::Acquire) == 0
        {
            shard.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let hit = {
            let guard = shard.state.read();
            if guard.generation != target_gen {
                None
            } else {
                guard.lru.peek(key).cloned()
            }
        };
        let Some(item) = hit else {
            shard.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let prev_hits = shard.hits.fetch_add(1, Ordering::Relaxed);
        if prev_hits.trailing_zeros() >= 4
            && let Some(mut guard) = shard.state.try_write()
            && guard.generation == target_gen
        {
            let _ = guard.lru.get(key);
        }
        Some(item)
    }

    /// Zero-copy read of a committed item's value bytes under a shared reader lock.
    ///
    /// `f` must not re-enter this cache.
    pub fn with_value_bytes<R>(&self, key: &StorageKey, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let target_gen = self.generation.load(Ordering::Acquire);
        if self.populated_generation.load(Ordering::Acquire) < target_gen.saturating_add(1) {
            return None;
        }
        let shard = &self.shards[self.shard_index(key)];
        if shard.generation.load(Ordering::Acquire) != target_gen
            || shard.len.load(Ordering::Acquire) == 0
        {
            return None;
        }
        let out = {
            let guard = shard.state.read();
            if guard.generation != target_gen {
                None
            } else {
                guard
                    .lru
                    .peek(key)
                    .map(|item| f(item.value_bytes().as_ref()))
            }
        };
        let value = out?;
        let prev_hits = shard.hits.fetch_add(1, Ordering::Relaxed);
        if prev_hits.trailing_zeros() >= 4
            && let Some(mut guard) = shard.state.try_write()
            && guard.generation == target_gen
        {
            let _ = guard.lru.get(key);
        }
        Some(value)
    }

    /// Retains a committed item read from backing storage under the cache's
    /// current generation.
    pub fn insert(&self, key: StorageKey, item: StorageItem) {
        let expected_gen = self.generation.load(Ordering::Acquire);
        self.insert_for_generation(expected_gen, key, item);
    }

    /// Retains a committed item only if the cache is still scoped to
    /// `expected_gen`, preventing stale pre-commit reads from poisoning a newer
    /// generation. Returns `true` iff the entry was retained in the hot cache.
    pub fn insert_for_generation(
        &self,
        expected_gen: u64,
        key: StorageKey,
        item: StorageItem,
    ) -> bool {
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        let shard = &self.shards[self.shard_index(&key)];
        let mut guard = shard.state.write();
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        if guard.generation != expected_gen {
            guard.lru.clear();
            guard.generation = expected_gen;
        }
        // Monotonically publish that `expected_gen` may contain entries BEFORE
        // mutating `guard.lru` or publishing `shard.len`/`shard.generation`,
        // so concurrent `invalidate()` can never skip this shard early and a
        // lagging writer can never rewind `populated_generation`.
        self.populated_generation
            .fetch_max(expected_gen.saturating_add(1), Ordering::AcqRel);
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        let prev_len = guard.lru.len();
        let displaced = guard.lru.push(key, item);
        let new_len = guard.lru.len();
        shard.len.store(new_len, Ordering::Release);
        shard.generation.store(expected_gen, Ordering::Release);
        drop(guard);
        if displaced.is_some() && new_len == prev_len {
            shard.evictions.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Drops a key because the current execution wrote it.
    pub fn invalidate(&self, key: &StorageKey) {
        let target_gen = self.generation.load(Ordering::Acquire);
        if self.populated_generation.load(Ordering::Acquire) < target_gen.saturating_add(1) {
            return;
        }
        let shard = &self.shards[self.shard_index(key)];
        if shard.generation.load(Ordering::Acquire) != target_gen
            || shard.len.load(Ordering::Acquire) == 0
        {
            return;
        }
        let mut guard = shard.state.write();
        if guard.generation != target_gen {
            return;
        }
        let removed = guard.lru.pop(key);
        if removed.is_some() {
            shard.len.store(guard.lru.len(), Ordering::Release);
            shard.invalidations.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Drops every retained entry.
    pub fn clear(&self) {
        for shard in &self.shards {
            let mut guard = shard.state.write();
            guard.lru.clear();
            shard.len.store(0, Ordering::Release);
        }
    }

    /// Number of retained entries.
    pub fn len(&self) -> usize {
        let target_gen = self.generation.load(Ordering::Acquire);
        self.shards
            .iter()
            .filter(|s| s.generation.load(Ordering::Acquire) == target_gen)
            .map(|s| s.len.load(Ordering::Acquire))
            .sum()
    }

    /// Returns true when no entry is retained.
    pub fn is_empty(&self) -> bool {
        let target_gen = self.generation.load(Ordering::Acquire);
        self.shards.iter().all(|s| {
            s.generation.load(Ordering::Acquire) != target_gen || s.len.load(Ordering::Acquire) == 0
        })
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
        let target_gen = self.generation.load(Ordering::Acquire);
        let mut hits = 0u64;
        let mut misses = 0u64;
        let mut evictions = 0u64;
        let mut invalidations = 0u64;
        let mut retained_entries = 0usize;
        for shard in &self.shards {
            hits = hits.saturating_add(shard.hits.load(Ordering::Relaxed));
            misses = misses.saturating_add(shard.misses.load(Ordering::Relaxed));
            evictions = evictions.saturating_add(shard.evictions.load(Ordering::Relaxed));
            invalidations =
                invalidations.saturating_add(shard.invalidations.load(Ordering::Relaxed));
            if shard.generation.load(Ordering::Acquire) == target_gen {
                retained_entries =
                    retained_entries.saturating_add(shard.len.load(Ordering::Acquire));
            }
        }
        HotKeyCacheStatsSnapshot {
            counters: CacheCountersSnapshot {
                hits,
                misses,
                evictions,
            },
            invalidations,
            retained_entries,
            capacity: self.capacity,
            shard_capacity: self.shard_capacity,
            shards: self.shards.len(),
        }
    }

    #[inline]
    fn shard_index(&self, key: &StorageKey) -> usize {
        // Use upper mixed bits for shard selection so the lower bits used by
        // hashbrown inside the shard remain independent.
        let h = (FastStorageHashBuilder.hash_one(key) >> 32) as usize;
        if self.shards.len().is_power_of_two() {
            h & (self.shards.len() - 1)
        } else {
            h % self.shards.len()
        }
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
    fn stale_generation_cannot_disable_invalidate() {
        let cache = HotKeyCache::new(16, 4);
        cache.ensure_generation(1);
        cache.ensure_generation(2);
        assert!(cache.insert_for_generation(2, key(7), item(0xAA)));
        assert!(!cache.insert_for_generation(1, key(8), item(0xBB)));
        assert!(cache.with_value_bytes(&key(7), |b| b == [0xAA]).unwrap());
        cache.invalidate(&key(7));
        assert!(cache.get(&key(7)).is_none());

        // Clear + re-insert in same generation must stay invalidatable.
        assert!(cache.insert_for_generation(2, key(9), item(0xCC)));
        cache.clear();
        assert!(cache.insert_for_generation(2, key(9), item(0xDD)));
        cache.invalidate(&key(9));
        assert!(cache.get(&key(9)).is_none());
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
