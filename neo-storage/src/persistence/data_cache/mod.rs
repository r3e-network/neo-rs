/// Copy-on-write storage data cache implementation.
pub mod cache;
mod prefetch;
mod storage_watch;
/// Trackable entry types, configuration, and errors for data caches.
pub mod trackable;

pub use cache::{OnEntryDelegate, PersistenceDataCache, StorageAccessObserver};
pub(crate) use cache::{StoreFindFn, StoreGetFn};
pub use prefetch::{PrefetchConfig, PrefetchLimits, PrefetchMetricsSnapshot, PrefetchPattern};
pub use trackable::{
    DataCacheConfig, DataCacheError, DataCacheResult, LiveStorageItem, RawWriteArena, Trackable,
    TrackableEntry, live_storage_item,
};
