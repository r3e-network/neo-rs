/// Copy-on-write storage data cache implementation.
pub mod cache;
mod storage_watch;
/// Trackable entry types, configuration, and errors for data caches.
pub mod trackable;

pub use cache::{
    OnEntryDelegate, PersistenceDataCache, StateReadsSuspendGuard, StorageAccessObserver,
};
pub(crate) use cache::{StoreFindFn, StoreGetFn};
pub use trackable::{
    DataCacheConfig, DataCacheError, DataCacheResult, LiveStorageItem, OverlayStorageItem,
    RawWriteArena, Trackable, TrackableEntry, live_storage_item,
};
