use super::super::node::Node;
use lru::LruCache;
use neo_primitives::codec::caching::cache_stats::hit_rate_percent;
use neo_primitives::{UINT256_SIZE, UInt256};
use parking_lot::RwLock;
use std::hash::{BuildHasher, Hasher};
use std::num::NonZero;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

/// Default capacity for the global node cache (number of nodes, not bytes)
const DEFAULT_NODE_CACHE_CAPACITY: usize = 1_000_000;

/// Maximum number of cache-line-aligned shards (power of 2).
const MAX_NODE_CACHE_SHARDS: usize = 64;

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
        // Rotate past the 6 shard-selector bits (`bytes[0] & 0x3f`) and mix with
        // an odd 64-bit multiplier so both SwissTable `h1` (low bits) and `h2`
        // (top 7 bits) are decorrelated from the shard index across all 64 shards.
        let rotated = self.0.rotate_right(6);
        rotated.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (rotated >> 32)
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

#[repr(align(64))]
struct NodeCacheShard {
    lru: RwLock<LruCache<UInt256, Arc<Node>, UInt256HashBuilder>>,
    len: AtomicUsize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl NodeCacheShard {
    fn new(cap: NonZero<usize>) -> Self {
        Self {
            lru: RwLock::new(LruCache::with_hasher(cap, UInt256HashBuilder)),
            len: AtomicUsize::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }
}

/// High-performance sharded global LRU cache for MPT nodes with statistics tracking.
///
/// Shards nodes across up to 64 cache-line-aligned `RwLock` buckets indexed by
/// the first byte of the uniformly distributed SHA-256d node hash, eliminating
/// global lock and atomic cache-line contention under concurrent RPC/sync traffic.
pub struct GlobalNodeCache {
    shards: Box<[NodeCacheShard]>,
    shard_mask: usize,
    capacity: NonZero<usize>,
}

impl std::fmt::Debug for GlobalNodeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalNodeCache")
            .field("shards", &self.shards.len())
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
        let cap = capacity.get();
        // Use 64 cache-line-aligned shards for production-sized caches whose
        // capacity divides evenly across shards (including `DEFAULT_NODE_CACHE_CAPACITY`),
        // and keep exact global LRU order for small test/custom capacities.
        let shard_count = if cap >= 4096 && cap.is_multiple_of(MAX_NODE_CACHE_SHARDS) {
            MAX_NODE_CACHE_SHARDS
        } else {
            1
        };
        let shard_cap = NonZero::new(cap / shard_count).unwrap();
        let shards: Vec<NodeCacheShard> = (0..shard_count)
            .map(|_| NodeCacheShard::new(shard_cap))
            .collect();
        Self {
            shards: shards.into_boxed_slice(),
            shard_mask: shard_count - 1,
            capacity,
        }
    }

    #[inline]
    fn shard(&self, key: &UInt256) -> &NodeCacheShard {
        &self.shards[(key.as_ref()[0] as usize) & self.shard_mask]
    }

    /// Gets a cached node by hash, updating hit/miss statistics.
    ///
    /// Returns `None` if the node is not in the cache (counts as miss).
    ///
    /// A hit clones the `Arc` under a shared shard lock. One hit in sixteen also
    /// moves that node to the front of the shard's LRU list without stalling readers.
    #[must_use]
    pub fn get(&self, key: &UInt256) -> Option<Arc<Node>> {
        let shard = self.shard(key);
        if shard.len.load(Ordering::Acquire) == 0 {
            shard.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let hit = shard.lru.read().peek(key).map(Arc::clone);
        let Some(node) = hit else {
            shard.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let prev_hits = shard.hits.fetch_add(1, Ordering::Relaxed);
        if prev_hits.trailing_zeros() >= 4
            && let Some(mut guard) = shard.lru.try_write()
        {
            let _ = guard.get(key);
        }
        Some(node)
    }

    /// Batch-fetches cached nodes, returning hits in caller order.
    #[must_use]
    pub fn get_batch(&self, keys: &[UInt256]) -> Vec<Option<Arc<Node>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if self.shards.len() == 1 {
            let shard = &self.shards[0];
            if shard.len.load(Ordering::Acquire) == 0 {
                shard.misses.fetch_add(keys.len() as u64, Ordering::Relaxed);
                return vec![None; keys.len()];
            }
            let guard = shard.lru.read();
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
            shard.hits.fetch_add(hits, Ordering::Relaxed);
            shard.misses.fetch_add(misses, Ordering::Relaxed);
            return results;
        }
        keys.iter().map(|key| self.get(key)).collect()
    }

    /// Inserts a node into the cache, evicting LRU entries if its shard is at capacity.
    pub fn put(&self, key: UInt256, value: Arc<Node>) {
        let shard = self.shard(&key);
        let mut guard = shard.lru.write();
        guard.push(key, value);
        shard.len.store(guard.len(), Ordering::Release);
    }

    /// Batch-inserts nodes into their owning shards.
    pub fn put_batch(&self, items: impl IntoIterator<Item = (UInt256, Arc<Node>)>) {
        if self.shards.len() == 1 {
            let mut iter = items.into_iter().peekable();
            if iter.peek().is_none() {
                return;
            }
            let shard = &self.shards[0];
            let mut guard = shard.lru.write();
            for (key, value) in iter {
                guard.push(key, value);
            }
            shard.len.store(guard.len(), Ordering::Release);
            return;
        }
        for (key, value) in items {
            self.put(key, value);
        }
    }

    /// Removes a node from the cache.
    pub fn remove(&self, key: &UInt256) {
        let shard = self.shard(key);
        if shard.len.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut guard = shard.lru.write();
        if guard.pop(key).is_some() {
            shard.len.store(guard.len(), Ordering::Release);
        }
    }

    /// Batch-removes nodes from their owning shards.
    pub fn remove_batch<'a>(&self, keys: impl IntoIterator<Item = &'a UInt256>) {
        for key in keys {
            self.remove(key);
        }
    }

    /// Returns cache statistics as `(hits, misses, hit_rate_percent)`.
    ///
    /// The hit rate is expressed as a percentage (0.0 to 100.0).
    #[must_use]
    pub fn stats(&self) -> (u64, u64, f32) {
        let mut hits = 0u64;
        let mut misses = 0u64;
        for shard in &self.shards {
            hits = hits.saturating_add(shard.hits.load(Ordering::Relaxed));
            misses = misses.saturating_add(shard.misses.load(Ordering::Relaxed));
        }
        (hits, misses, hit_rate_percent(hits, misses) as f32)
    }

    /// Clears all entries from the cache.
    #[allow(dead_code)] // WIP: cache integration not yet wired
    pub fn clear(&self) {
        for shard in &self.shards {
            shard.lru.write().clear();
            shard.len.store(0, Ordering::Release);
        }
    }

    /// Returns the current number of cached nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.len.load(Ordering::Acquire))
            .sum()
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
