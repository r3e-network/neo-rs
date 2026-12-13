pub mod commit_profile;
/// Copy-on-write data cache and prefetching helpers.
pub mod data_cache;
/// Immutable detached storage snapshots and disposable overlays.
pub mod detached_snapshot;
pub mod hot_key_cache;
/// Keyed multi-map index implementations (`BTreeIndex`, `HashIndex`).
pub mod index;
/// Storage backend providers (`MemoryStore`, `RocksDBStoreProvider`).
pub mod providers;
/// LRU read cache with negative-lookup bloom filter.
pub mod read_cache;
/// Read-only storage traits.
pub mod read_only_store;
/// Storage seek direction enum.
pub mod seek_direction;
pub mod serialization;
pub mod storage;
/// Core `Store` trait and cache telemetry types.
pub mod store;
pub mod store_cache;
/// Global factory registry for storage providers.
pub mod store_factory;
/// Storage provider trait and checkpoint metadata.
pub mod store_provider;
/// Point-in-time writable store snapshot trait and commit helpers.
pub mod store_snapshot;
/// Cache entry tracking state enum.
pub mod track_state;
pub mod transaction;
pub mod write_batch_buffer;
/// Write-only storage trait.
pub mod write_store;

pub use commit_profile::{StoreCommitProfiler, StoreCommitStage};
pub use data_cache::{
    LiveStorageItem, PersistenceDataCache, StorageAccessObserver, Trackable, live_storage_item,
};
pub use detached_snapshot::{
    DetachedSnapshot, DetachedSnapshotEntry, DetachedSnapshotError, DetachedSnapshotLimits,
    DisposableOverlay,
};
pub use hot_key_cache::{
    DEFAULT_HOT_KEY_CACHE_CAPACITY, HOT_KEY_CACHE_SHARDS, HotKeyCache, HotKeyCacheStats,
    HotKeyCacheStatsSnapshot,
};
pub use read_cache::{
    PrefetchAdmission, PrefetchHint, ReadCache, ReadCacheConfig, ReadCacheStats,
    ReadCacheStatsSnapshot, StorageReadCache,
};
pub use read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric};
pub use seek_direction::SeekDirection;
pub use store::{
    CacheUsageStats, Store, StoreAccelerationStats, StoreCacheStats, StoreKeySpace,
    StoreKeySpaceReport,
};
pub use store_cache::StoreCache;
pub use store_factory::StoreFactory;
pub use store_provider::{StoreCheckpoint, StoreProvider, StoreSizes};
pub use store_snapshot::{StoreSnapshot, commit_snapshot, with_exclusive_snapshot};
pub use track_state::TrackState;
pub use transaction::StoreTransaction;
pub use write_store::WriteStore;
