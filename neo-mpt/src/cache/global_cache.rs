use super::super::node::Node;
use lru::LruCache;
use neo_primitives::codec::caching::cache_stats::{CacheCounters, hit_rate_percent};
use neo_primitives::{UINT256_SIZE, UInt256};
use parking_lot::RwLock;
use std::hash::{BuildHasher, Hasher};
use std::num::NonZero;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

/// Default capacity for the global node cache (number of nodes, not bytes)
const DEFAULT_NODE_CACHE_CAPACITY: usize = 1_000_000; // Increased from 500K

#[derive(Default, Clone, Copy)]
pub(super) struct UInt256HashBuilder;

pub(super) struct UInt256Hasher(u64);

impl BuildHasher for UInt256HashBuilder {
    type Hasher = UInt256Hasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        UInt256Hasher(0)
    }
}

impl Hasher for UInt256Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if let Some(chunk) = bytes.get(..8) {
            let word = u64::from_ne_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            self.0 = self.0.rotate_left(5).wrapping_mul(0x517cc1b727220a95) ^ word;
        } else {
            for &byte in bytes {
                self.0 = self.0.rotate_left(5).wrapping_mul(0x517cc1b727220a95) ^ u64::from(byte);
            }
        }
    }
}

/// Prefix byte every MPT node storage key starts with.
pub const NODE_KEY_PREFIX: u8 = 0xf0;

/// Builds the canonical storage key of the MPT node with hash `hash`.
///
/// The layout — [`NODE_KEY_PREFIX`] followed by the 32-byte node hash — is the
/// single authoritative node-key format of this module. [`super::super::Trie`],
/// [`super::MptCache`] and any external [`super::MptStoreSnapshot`] (for example the state
/// service recovering a root node) must address nodes through this function
/// rather than re-deriving the byte layout.
pub fn node_key(hash: &UInt256) -> Vec<u8> {
    key_with_prefix(NODE_KEY_PREFIX, hash)
}

/// Single construction site of the `prefix || hash` node-key layout.
pub(super) fn key_with_prefix(prefix: u8, hash: &UInt256) -> Vec<u8> {
    let mut buffer = Vec::with_capacity(1 + UINT256_SIZE);
    buffer.push(prefix);
    buffer.extend_from_slice(hash.as_ref());
    buffer
}

/// High-performance global LRU cache for MPT nodes with statistics tracking.
///
/// This cache persists across block boundaries and stores fully-deserialized `Arc<Node>`
/// objects, eliminating ~250K+ deserializations per block. Critical fix confirmed by
/// Sarah's research that identified the old `Vec<u8>` caching as a major bottleneck.
///
/// Features:
/// - Thread-safe using `parking_lot::RwLock` for better concurrency
/// - Atomic hit/miss counters for real-time monitoring
/// - Double capacity (1M entries) compared to previous implementation
/// - Zero-deserialization on cache hits (returns `Arc<Node>` directly)
pub struct GlobalNodeCache {
    inner: RwLock<LruCache<UInt256, Arc<Node>, UInt256HashBuilder>>,
    len: AtomicUsize,
    capacity: NonZero<usize>,
    counters: CacheCounters,
}

impl std::fmt::Debug for GlobalNodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalNodeCache")
            .field("capacity", &self.capacity)
            .field("len", &self.len())
            .finish()
    }
}

impl GlobalNodeCache {
    /// Creates a new empty global node cache with default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(NonZero::new(DEFAULT_NODE_CACHE_CAPACITY).unwrap())
    }

    /// Creates an empty cache with the specified nonzero node capacity.
    #[must_use]
    pub fn with_capacity(capacity: NonZero<usize>) -> Self {
        Self {
            inner: RwLock::new(LruCache::with_hasher(capacity, UInt256HashBuilder)),
            len: AtomicUsize::new(0),
            capacity,
            counters: CacheCounters::new(),
        }
    }

    /// Gets a cached node by hash, updating hit/miss statistics.
    ///
    /// Returns `None` if the node is not in the cache (counts as miss).
    ///
    /// A hit clones the `Arc` under a shared lock. One hit in sixteen also
    /// moves that node to the front of the LRU list. The cached node is not
    /// modified.
    #[must_use]
    pub fn get(&self, key: &UInt256) -> Option<Arc<Node>> {
        if self.len.load(Ordering::Acquire) == 0 {
            self.counters.record_miss();
            return None;
        }
        let hit = self.inner.read().peek(key).map(Arc::clone);
        let Some(node) = hit else {
            self.counters.record_miss();
            return None;
        };
        let hits = self.counters.record_hit();
        // Every sixteenth hit opportunistically refreshes the entry's LRU position without stalling readers.
        if hits.trailing_zeros() >= 4
            && let Some(mut guard) = self.inner.try_write()
        {
            let _ = guard.get(key);
        }
        Some(node)
    }

    /// Batch-fetches cached nodes under a single shared lock acquisition, returning hits in caller order.
    #[must_use]
    pub fn get_batch(&self, keys: &[UInt256]) -> Vec<Option<Arc<Node>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if self.len.load(Ordering::Acquire) == 0 {
            self.counters.record_misses(keys.len() as u64);
            return vec![None; keys.len()];
        }
        let guard = self.inner.read();
        let mut hits = 0u64;
        let mut misses = 0u64;
        let results: Vec<Option<Arc<Node>>> = keys
            .iter()
            .map(|key| match guard.peek(key) {
                Some(node) => {
                    hits += 1;
                    Some(Arc::clone(node))
                }
                None => {
                    misses += 1;
                    None
                }
            })
            .collect();
        drop(guard);
        self.counters.record_hits(hits);
        self.counters.record_misses(misses);
        results
    }

    /// Inserts a node into the cache, evicting LRU entries if at capacity.
    pub fn put(&self, key: UInt256, value: Arc<Node>) {
        let mut guard = self.inner.write();
        guard.push(key, value);
        self.len.store(guard.len(), Ordering::Release);
    }

    /// Batch-inserts nodes into the cache under a single exclusive lock acquisition.
    pub fn put_batch(&self, items: impl IntoIterator<Item = (UInt256, Arc<Node>)>) {
        let mut iter = items.into_iter().peekable();
        if iter.peek().is_none() {
            return;
        }
        let mut guard = self.inner.write();
        for (key, value) in iter {
            guard.push(key, value);
        }
        self.len.store(guard.len(), Ordering::Release);
    }

    /// Removes a node from the cache.
    pub fn remove(&self, key: &UInt256) {
        let mut guard = self.inner.write();
        if guard.pop(key).is_some() {
            self.len.store(guard.len(), Ordering::Release);
        }
    }

    /// Batch-removes nodes from the cache under a single exclusive lock acquisition.
    pub fn remove_batch<'a>(&self, keys: impl IntoIterator<Item = &'a UInt256>) {
        if self.len.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut guard = self.inner.write();
        let mut removed = false;
        for key in keys {
            if guard.pop(key).is_some() {
                removed = true;
            }
        }
        if removed {
            self.len.store(guard.len(), Ordering::Release);
        }
    }

    /// Returns cache statistics as `(hits, misses, hit_rate_percent)`.
    ///
    /// The hit rate is expressed as a percentage (0.0 to 100.0).
    #[must_use]
    pub fn stats(&self) -> (u64, u64, f32) {
        let snapshot = self.counters.snapshot();
        (
            snapshot.hits,
            snapshot.misses,
            hit_rate_percent(snapshot.hits, snapshot.misses) as f32,
        )
    }

    /// Clears all entries from the cache.
    #[allow(dead_code)] // WIP: cache integration not yet wired
    pub fn clear(&self) {
        let mut guard = self.inner.write();
        guard.clear();
        self.len.store(0, Ordering::Release);
    }

    /// Returns the current number of cached nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// Returns the configured maximum number of nodes.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity.get()
    }

    /// Returns `true` when the cache holds no nodes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for GlobalNodeCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Global cross-block LRU cache singleton instance.
pub static GLOBAL_NODE_CACHE: LazyLock<GlobalNodeCache> = LazyLock::new(GlobalNodeCache::new);

// Utility functions for cache monitoring
/// Returns current cache statistics as (hits, misses, hit_rate_percentage)
pub fn get_cache_stats() -> (u64, u64, f32) {
    GLOBAL_NODE_CACHE.stats()
}

/// Returns current cache entry count  
pub fn get_cache_count() -> usize {
    GLOBAL_NODE_CACHE.len()
}
