use crate::persistence::data_cache::prefetch::PrefetchConfig;
use crate::persistence::read_cache::ReadCacheConfig;
use crate::types::{StorageItem, StorageKey};
use hashbrown::HashMap;
use parking_lot::RwLock;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use thiserror::Error;

/// Represents an entry in the cache.
pub use crate::cache::Trackable;

/// Shared mutable storage-item cell used by [`crate::persistence::PersistenceDataCache::find_live_items`]
/// so [`StorageIterator`](crate) mirrors C# `DataCache.Seek` live `Trackable.Item` references.
pub type LiveStorageItem = Arc<RwLock<StorageItem>>;

/// Wraps a [`StorageItem`] in a [`LiveStorageItem`] cell.
#[inline]
#[must_use]
pub fn live_storage_item(item: StorageItem) -> LiveStorageItem {
    Arc::new(RwLock::new(item))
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

/// Internal state protected by RwLock for thread-safe Copy-on-Write
pub(crate) struct InnerState {
    pub(crate) dictionary: HashMap<StorageKey, Trackable, FastStorageHashBuilder>,
    pub(crate) live_cells: HashMap<StorageKey, LiveStorageItem, FastStorageHashBuilder>,
    /// Pre-serialized raw `(key, value)` writes that bypass `StorageKey`/`StorageItem`
    /// and `HashMap` indexing (used for immutable content-addressed MPT full-state nodes).
    pub(crate) bulk_raw_writes: Vec<(Vec<u8>, Vec<u8>)>,
    /// Bitmask of `STATE_ROOT_STORAGE_ID` (`i32::MIN`) prefix bytes present in `dictionary`.
    pub(crate) state_root_dict_prefix_mask: u64,
}

impl InnerState {
    pub(crate) fn new() -> Self {
        Self {
            dictionary: HashMap::with_hasher(FastStorageHashBuilder),
            live_cells: HashMap::with_hasher(FastStorageHashBuilder),
            bulk_raw_writes: Vec::new(),
            state_root_dict_prefix_mask: 0,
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
    /// Enable read caching with LRU
    pub enable_read_cache: bool,
    /// Read cache configuration
    pub read_cache_config: ReadCacheConfig,
    /// Enable the sharded hot-key cache for committed storage reads
    pub enable_hot_key_cache: bool,
    /// Total entry bound of the hot-key cache (spread over a fixed shard count)
    pub hot_key_cache_capacity: usize,
    /// Speculative prefetch configuration (disabled unless explicitly enabled)
    pub prefetch: PrefetchConfig,
}

impl Default for DataCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 100000,
            track_reads_in_write_cache: true,
            enable_read_cache: true,
            read_cache_config: ReadCacheConfig::default(),
            enable_hot_key_cache: true,
            hot_key_cache_capacity:
                crate::persistence::hot_key_cache::DEFAULT_HOT_KEY_CACHE_CAPACITY,
            prefetch: PrefetchConfig::default(),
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
