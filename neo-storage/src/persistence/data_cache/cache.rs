use super::storage_watch::log_watched_storage_event;
use super::trackable::{
    DataCacheConfig, DataCacheError, DataCacheResult, InnerState, LiveStorageItem,
    OverlayStorageItem, RawWriteArena, RawWriteIndex, SharedCacheState, Trackable,
    live_storage_item,
};
use crate::persistence::hot_key_cache::{
    HOT_KEY_CACHE_SHARDS, HotKeyCache, HotKeyCacheStatsSnapshot,
};
use crate::persistence::read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric};
use crate::persistence::store::Store;
use crate::persistence::store_snapshot::StoreSnapshot;
use crate::state_reads::BlockStateReadsCollector;
use crate::types::SeekDirection;
use crate::types::{StorageItem, StorageKey, TrackState};
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tracing::{debug, warn};

mod bulk;
mod commit;
mod construct;
mod find;
#[cfg(test)]
mod tests;
mod traits;

use bulk::StoreMultiGetRawFn;

/// Delegate for storage entries
pub type OnEntryDelegate =
    Arc<dyn Fn(&PersistenceDataCache, &StorageKey, &StorageItem) + Send + Sync>;

/// Represents a cache for the underlying storage of the NEO blockchain.
pub(crate) type StoreGetFn = dyn Fn(&StorageKey) -> Option<StorageItem> + Send + Sync;
pub(crate) type StoreWithRawFn = dyn Fn(&[u8], &mut dyn FnMut(&[u8])) -> bool + Send + Sync;
pub(crate) type StoreMultiGetFn = dyn Fn(&[StorageKey]) -> Vec<Option<StorageItem>> + Send + Sync;
pub(crate) type StoreFindFn =
    dyn Fn(Option<&StorageKey>, SeekDirection) -> Vec<(StorageKey, StorageItem)> + Send + Sync;
/// Bounded scan delegate: `(prefix, exclusive cursor, direction, limit)`.
///
/// Prefetch asks the backing store for at most `limit` rows inside `prefix`
/// instead of collecting a whole prefix range and discarding the tail.
pub(crate) type StoreSeekFn = dyn Fn(
        Option<&StorageKey>,
        Option<&StorageKey>,
        SeekDirection,
        usize,
    ) -> Vec<(StorageKey, StorageItem)>
    + Send
    + Sync;
pub(crate) type CommitApplyFn = dyn Fn(&[(StorageKey, Trackable)]) + Send + Sync;
/// Monotonic version probe of a mutable backing store. Values must change on
/// every commit that can alter previously read entries.
pub(crate) type GenerationSource = dyn Fn() -> u64 + Send + Sync;

/// RAII guard that suspends state-reads collection on a [`PersistenceDataCache`]
/// until dropped, restoring the prior collector even on unwind.
#[derive(Debug)]
pub struct StateReadsSuspendGuard<'a> {
    cache: &'a PersistenceDataCache,
    saved: Option<Arc<BlockStateReadsCollector>>,
}

impl Drop for StateReadsSuspendGuard<'_> {
    fn drop(&mut self) {
        if let Some(collector) = self.saved.take() {
            self.cache.set_state_reads_collector(Some(collector));
        }
    }
}

/// Observer notified of reads, range scans, and writes against a [`PersistenceDataCache`].
pub trait StorageAccessObserver: Send + Sync {
    /// Invoked on cache read lookups (`get`, `try_get`, `try_multi_get_uncached`).
    fn on_read(&self, key: &StorageKey, present: bool);
    /// Invoked on range scans (`find`, `seek_limited`) with the scanned prefix and returned keys.
    fn on_find(&self, prefix: Option<&StorageKey>, returned_keys: &[StorageKey]);
    /// Invoked on successful writes (`try_add`, `try_update`, `try_delete`, `try_update_batch_uncached`).
    fn on_write(&self, key: &StorageKey);
}

/// Legacy callback bundle for closure-backed caches (`new_with_store` / `set_store_*`).
#[derive(Clone, Default)]
pub(crate) struct CallbackBacking {
    pub(crate) store_get: Option<Arc<StoreGetFn>>,
    pub(crate) store_with_raw: Option<Arc<StoreWithRawFn>>,
    pub(crate) store_multi_get: Option<Arc<StoreMultiGetFn>>,
    pub(crate) store_multi_get_raw: Option<Arc<StoreMultiGetRawFn>>,
    pub(crate) store_find: Option<Arc<StoreFindFn>>,
    pub(crate) store_seek: Option<Arc<StoreSeekFn>>,
}

/// Single shared backing store, MVCC snapshot, or callback bundle, shrinking
/// `PersistenceDataCache` by eliminating six inline `Option<Arc<dyn Fn>>` fields.
#[derive(Clone)]
pub(crate) enum StoreBacking {
    Store(Arc<dyn Store>),
    Snapshot(Arc<dyn StoreSnapshot>),
    Callbacks(Arc<CallbackBacking>),
}

/// Represents a cache for the underlying storage of the NEO blockchain.
pub struct PersistenceDataCache {
    /// Consolidated shared state and lock-free presence masks behind a single `Arc`.
    shared: Arc<SharedCacheState>,
    /// Read-only flag (determines if changes are tracked)
    read_only: bool,
    /// Callbacks for read events (lazily initialized on root caches only)
    on_read: OnceLock<Arc<RwLock<Vec<OnEntryDelegate>>>>,
    /// Lock-free flag indicating at least one `on_read` callback is registered
    has_on_read: AtomicBool,
    /// Callbacks for update events (lazily initialized on root caches only)
    on_update: OnceLock<Arc<RwLock<Vec<OnEntryDelegate>>>>,
    /// Lock-free flag indicating at least one `on_update` callback is registered
    has_on_update: AtomicBool,
    /// Single direct backing handle for store-, snapshot-, or callback-backed caches.
    pub(crate) backing: Option<StoreBacking>,
    /// Optional sharded hot-key cache for committed reads
    hot_key_cache: Option<Arc<HotKeyCache>>,
    /// Configuration
    config: DataCacheConfig,
    /// Optional commit sink used by cloned overlays to propagate tracked
    /// changes into their parent cache (mirrors Neo C# ClonedCache semantics).
    commit_apply: Option<Arc<CommitApplyFn>>,
    /// Parent cache for zero-clone draining overlay commits and direct read delegation.
    commit_parent: Option<Arc<PersistenceDataCache>>,
    /// When `true`, `commit_parent` is used strictly as a read fallback (isolated forks never commit to it).
    isolated_fork: bool,
    /// Optional backing-store version probe. Store-backed caches set this so
    /// reads served from mirrors/LRU cannot outlive an external commit.
    generation_source: Option<Arc<GenerationSource>>,
    /// Identity of the backing store (see `ReadOnlyStoreGeneric::store_token`).
    store_token: usize,
    /// Optional per-overlay storage access observer for read/write set tracking.
    access_observer: RwLock<Option<Arc<dyn StorageAccessObserver>>>,
    /// Lock-free gate checked before acquiring `access_observer`.
    has_access_observer: AtomicBool,
    /// Optional per-block state-reads collector shared by canonical overlays.
    state_reads_collector: RwLock<Option<Arc<BlockStateReadsCollector>>>,
    /// Lock-free gate checked before acquiring `state_reads_collector`.
    has_state_reads_collector: AtomicBool,
    /// Whether the underlying store benefits from batched pre-execution `multi_get` warming.
    benefits_from_prewarm: bool,
}

impl Drop for PersistenceDataCache {
    fn drop(&mut self) {
        let mut next = self.commit_parent.take();
        while let Some(arc_parent) = next {
            match Arc::try_unwrap(arc_parent) {
                Ok(mut parent) => {
                    next = parent.commit_parent.take();
                }
                Err(_) => break,
            }
        }
    }
}

impl std::fmt::Debug for PersistenceDataCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistenceDataCache")
            .field("read_only", &self.read_only)
            .field("config", &self.config)
            .field("store_token", &self.store_token)
            .field(
                "observed_generation",
                &self.shared.observed_generation.load(Ordering::Relaxed),
            )
            .field("has_backing", &self.backing.is_some())
            .field("has_store_get", &self.has_backing_get())
            .field("has_store_find", &self.has_backing_find())
            .field("has_store_seek", &self.has_backing_seek())
            .field("has_hot_key_cache", &self.hot_key_cache.is_some())
            .field("has_commit_apply", &self.commit_apply.is_some())
            .field("has_generation_source", &self.generation_source.is_some())
            .finish_non_exhaustive()
    }
}

fn key_matches_prefix(key: &StorageKey, prefix: Option<&[u8]>) -> bool {
    // An absent prefix matches every key.
    prefix.is_none_or(|prefix| key.starts_with_serialized(prefix))
}

#[inline]
fn key_matches_storage_prefix(key: &StorageKey, prefix: Option<&StorageKey>) -> bool {
    let Some(p) = prefix else {
        return true;
    };
    if !key.is_short_raw() && !p.is_short_raw() {
        return key.id == p.id && key.suffix().starts_with(p.suffix());
    }
    p.with_serialized_bytes(|prefix_bytes| key.starts_with_serialized(prefix_bytes))
}

fn visible_trackable_item(trackable: &Trackable) -> Option<StorageItem> {
    match trackable.state {
        TrackState::Deleted | TrackState::NotFound => None,
        _ => Some(trackable.item.clone()),
    }
}

fn overlay_item(
    key: &StorageKey,
    trackable: &Trackable,
    mirrors: u64,
) -> Option<Option<StorageItem>> {
    match trackable.state {
        TrackState::Added | TrackState::Changed => Some(Some(trackable.item.clone())),
        TrackState::Deleted | TrackState::NotFound => Some(None),
        TrackState::None
            if mirrors != 0 && mirrors & PersistenceDataCache::overlay_mirror_bit(key.id) != 0 =>
        {
            Some(Some(trackable.item.clone()))
        }
        TrackState::None => None,
    }
}

impl Clone for PersistenceDataCache {
    fn clone(&self) -> Self {
        let on_read = OnceLock::new();
        if let Some(existing) = self.on_read.get() {
            let _ = on_read.set(Arc::clone(existing));
        }
        let on_update = OnceLock::new();
        if let Some(existing) = self.on_update.get() {
            let _ = on_update.set(Arc::clone(existing));
        }
        let observer = self.current_access_observer();
        let has_observer = observer.is_some();
        let collector = if self.isolated_fork {
            None
        } else {
            self.current_state_reads_collector()
        };
        let has_collector = collector.is_some();
        Self {
            shared: Arc::clone(&self.shared),
            read_only: self.read_only,
            on_read,
            has_on_read: AtomicBool::new(self.has_on_read.load(Ordering::Acquire)),
            on_update,
            has_on_update: AtomicBool::new(self.has_on_update.load(Ordering::Acquire)),
            backing: self.backing.clone(),
            hot_key_cache: self.hot_key_cache.clone(),
            config: self.config,
            commit_apply: self.commit_apply.as_ref().map(Arc::clone),
            commit_parent: self.commit_parent.as_ref().map(Arc::clone),
            isolated_fork: self.isolated_fork,
            generation_source: self.generation_source.as_ref().map(Arc::clone),
            store_token: self.store_token,
            access_observer: RwLock::new(observer),
            has_access_observer: AtomicBool::new(has_observer),
            state_reads_collector: RwLock::new(collector),
            has_state_reads_collector: AtomicBool::new(has_collector),
            benefits_from_prewarm: self.benefits_from_prewarm,
        }
    }
}

impl PersistenceDataCache {
    /// Creates a new PersistenceDataCache.
    pub fn new(read_only: bool) -> Self {
        Self::new_with_config(read_only, None, None, DataCacheConfig::default())
    }

    /// Creates a new PersistenceDataCache with configuration.
    pub fn with_config(read_only: bool, config: DataCacheConfig) -> Self {
        Self::new_with_config(read_only, None, None, config)
    }

    /// Records the identity of the backing store.
    pub fn set_store_token(&mut self, token: usize) {
        self.store_token = token;
    }

    /// Installs or clears the per-cache storage access observer.
    pub fn set_access_observer(&self, observer: Option<Arc<dyn StorageAccessObserver>>) {
        let active = observer.is_some();
        *self.access_observer.write() = observer;
        self.has_access_observer.store(active, Ordering::Release);
    }

    #[inline]
    pub(super) fn current_access_observer(&self) -> Option<Arc<dyn StorageAccessObserver>> {
        if !self.has_access_observer.load(Ordering::Relaxed) {
            return None;
        }
        self.access_observer.read().as_ref().map(Arc::clone)
    }

    /// Attaches or detaches the block state-reads collector for canonical reads.
    pub fn set_state_reads_collector(&self, collector: Option<Arc<BlockStateReadsCollector>>) {
        let active = collector.is_some();
        *self.state_reads_collector.write() = collector;
        self.has_state_reads_collector
            .store(active, Ordering::Release);
    }

    /// Temporarily detaches the active state-reads collector for the lifetime of
    /// the returned guard, restoring it automatically on drop (including unwinds).
    ///
    /// Fast path is lock-free when no collector is attached.
    #[inline]
    pub fn suspend_state_reads_collector(&self) -> StateReadsSuspendGuard<'_> {
        if !self.has_state_reads_collector.load(Ordering::Relaxed) {
            return StateReadsSuspendGuard {
                cache: self,
                saved: None,
            };
        }
        let mut guard = self.state_reads_collector.write();
        let saved = guard.take();
        self.has_state_reads_collector
            .store(false, Ordering::Release);
        StateReadsSuspendGuard { cache: self, saved }
    }

    /// Returns whether this cache or any ancestor overlay has a staged write
    /// (`Added`, `Changed`, or `Deleted`) for `(contract_id, prefix)`.
    #[must_use]
    pub fn has_pending_write_with_prefix(&self, contract_id: i32, prefix: u8) -> bool {
        if self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            let state = self.shared.inner.read();
            if state.dictionary.iter().any(|(key, entry)| {
                key.id() == contract_id
                    && key.suffix().first().copied() == Some(prefix)
                    && matches!(
                        entry.state,
                        TrackState::Added | TrackState::Changed | TrackState::Deleted
                    )
            }) {
                return true;
            }
        }
        if let Some(ref parent) = self.commit_parent {
            return parent.has_pending_write_with_prefix(contract_id, prefix);
        }
        false
    }

    /// Returns the attached state-reads collector, if any. Speculative isolated
    /// forks never report a collector.
    #[inline]
    pub fn current_state_reads_collector(&self) -> Option<Arc<BlockStateReadsCollector>> {
        if self.isolated_fork || !self.has_state_reads_collector.load(Ordering::Relaxed) {
            return None;
        }
        self.state_reads_collector.read().as_ref().map(Arc::clone)
    }

    #[inline]
    fn record_state_read_item(&self, key: &StorageKey, item: Option<&StorageItem>) {
        if !self.has_state_reads_collector.load(Ordering::Relaxed) || self.isolated_fork {
            return;
        }
        if let (Some(item), Some(collector)) = (item, self.current_state_reads_collector()) {
            collector.record_item(key, item);
        }
    }

    #[inline]
    pub(super) fn notify_observed_find<V>(
        &self,
        prefix: Option<&StorageKey>,
        rows: &[(StorageKey, V)],
    ) {
        if let Some(observer) = self.current_access_observer() {
            let keys: Vec<StorageKey> = rows.iter().map(|(key, _)| key.clone()).collect();
            observer.on_find(prefix, &keys);
        }
    }

    /// Reads a single key without polluting `read_cache` or `hot_key_cache`
    /// and without tracking `TrackState::None` mirrors in memory.
    #[inline]
    pub fn try_get_uncached(&self, key: &StorageKey) -> Option<StorageItem> {
        let result = self.try_get_unobserved(key);
        if let Some(observer) = self.current_access_observer() {
            observer.on_read(key, result.is_some());
        }
        result
    }

    /// Borrows the raw value bytes for `key` and invokes `f(bytes)` without
    /// allocating or cloning a `StorageItem`/`Vec<u8>` when served from the
    /// write dictionary, staged raw writes, or a zero-copy backing store
    /// (`MDBX` mmap, `RocksDB` pinned slices, or `MemoryStore`).
    ///
    /// Notifies any attached [`StorageAccessObserver`] so speculative RwSet
    /// tracking remains exact. `f` must not re-enter this cache (neither reads
    /// nor writes), as internal read locks or backend transaction guards may be
    /// held across the callback.
    #[inline]
    pub fn with_value_bytes<R>(&self, key: &StorageKey, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        if self.has_state_reads_collector.load(Ordering::Relaxed)
            && !self.isolated_fork
            && BlockStateReadsCollector::should_record(key)
        {
            let mut read_bytes: Option<Vec<u8>> = None;
            let result = self.with_value_bytes_unobserved(key, |bytes| {
                read_bytes = Some(bytes.to_vec());
                f(bytes)
            });
            if let Some(bytes) = read_bytes.as_deref()
                && let Some(collector) = self.current_state_reads_collector()
            {
                collector.record_bytes(key, bytes);
            }
            if let Some(observer) = self.current_access_observer() {
                observer.on_read(key, result.is_some());
            }
            return result;
        }
        let result = self.with_value_bytes_unobserved(key, f);
        if let Some(observer) = self.current_access_observer() {
            observer.on_read(key, result.is_some());
        }
        result
    }

    /// Borrows the raw value bytes for `key` without notifying the access observer.
    ///
    /// `f` must not re-enter this cache (neither reads nor writes).
    #[inline]
    pub fn with_value_bytes_unobserved<R>(
        &self,
        key: &StorageKey,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        self.refresh_if_store_changed();
        let mut f = Some(f);
        if key.id == i32::MIN
            && let Some(out) = self.try_with_bulk_raw_state_root_entry(key, |bytes| {
                f.take().expect("visitor invoked once")(bytes)
            })
        {
            return Some(out);
        }
        let f = f.expect("visitor unused");
        if self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            let state = self.shared.inner.read();
            if let Some(trackable) = state.dictionary.get(key) {
                return if matches!(trackable.state, TrackState::Deleted | TrackState::NotFound) {
                    None
                } else {
                    Some(f(trackable.item.value_bytes().as_ref()))
                };
            }
        }
        let mut f = Some(f);
        if self.benefits_from_prewarm
            && matches!(self.backing, Some(StoreBacking::Store(_)))
            && let Some(ref hot) = self.hot_key_cache
            && let Some(out) =
                hot.with_value_bytes(key, |bytes| f.take().expect("visitor invoked once")(bytes))
        {
            return Some(out);
        }
        self.with_value_bytes_from_backing(key, f.expect("visitor unused"))
    }

    #[inline]
    fn with_value_bytes_from_backing<R>(
        &self,
        key: &StorageKey,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        if let Some(backing) = &self.backing {
            match backing {
                StoreBacking::Store(store) => {
                    let mut f = Some(f);
                    let mut out = None;
                    key.with_serialized_bytes(|raw_key| {
                        store.with_raw_value_bytes(raw_key, &mut |bytes| {
                            if let Some(cb) = f.take() {
                                out = Some(cb(bytes));
                            }
                        });
                    });
                    out
                }
                StoreBacking::Snapshot(snapshot) => {
                    let mut f = Some(f);
                    let mut out = None;
                    key.with_serialized_bytes(|raw_key| {
                        snapshot.with_raw_value_bytes(raw_key, &mut |bytes| {
                            if let Some(cb) = f.take() {
                                out = Some(cb(bytes));
                            }
                        });
                    });
                    out
                }
                StoreBacking::Callbacks(callbacks) => {
                    if let Some(with_raw) = &callbacks.store_with_raw {
                        let mut f = Some(f);
                        let mut out = None;
                        key.with_serialized_bytes(|raw_key| {
                            with_raw(raw_key, &mut |bytes| {
                                if let Some(cb) = f.take() {
                                    out = Some(cb(bytes));
                                }
                            });
                        });
                        out
                    } else if let Some(store_get) = &callbacks.store_get {
                        store_get(key).map(|item| f(item.value_bytes().as_ref()))
                    } else if let Some(ref parent) = self.commit_parent {
                        parent.with_value_bytes_unobserved(key, f)
                    } else {
                        None
                    }
                }
            }
        } else if let Some(ref parent) = self.commit_parent {
            parent.with_value_bytes_unobserved(key, f)
        } else {
            None
        }
    }

    /// Reads the current value for `key` (staged entries before backing store)
    /// without recording a read-set observation or mutating the cache.
    pub fn try_get_unobserved(&self, key: &StorageKey) -> Option<StorageItem> {
        self.refresh_if_store_changed();
        // Match commit-side precedence: staged raw writes (`singleton` > `owned` > `bulk`)
        // supersede `dictionary` entries for Ledger/StateRoot keys.
        if let Some(item) = self.try_get_bulk_raw_state_root_entry(key) {
            return Some(item);
        }
        if self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            let state = self.shared.inner.read();
            if let Some(trackable) = state.dictionary.get(key) {
                return if matches!(trackable.state, TrackState::Deleted | TrackState::NotFound) {
                    None
                } else {
                    Some(trackable.item.clone())
                };
            }
        }
        if let Some(item) = self.backing_get(key) {
            return Some(item);
        }
        if !self.has_backing_get()
            && let Some(ref parent) = self.commit_parent
        {
            parent.try_get_unobserved(key)
        } else {
            None
        }
    }

    /// Reads `key` strictly from the underlying backing store or parent cache,
    /// bypassing this cache's staged overlay.
    ///
    /// Used to capture exact pre-images for undo logs and historical state
    /// changesets even when a handler's own cache wraps an older snapshot.
    #[must_use]
    pub fn try_get_backing(&self, key: &StorageKey) -> Option<StorageItem> {
        if self.has_backing_get() {
            self.backing_get(key)
        } else if let Some(ref parent) = self.commit_parent {
            parent.try_get_unobserved(key)
        } else {
            None
        }
    }

    /// Reads a batch of keys without polluting `read_cache` or `hot_key_cache`
    /// and without tracking `TrackState::None` mirrors in memory.
    ///
    /// Used by bulk cold-node resolution (such as level-wise MPT trie prefetching)
    /// so every key resolved from the backing store flows through a single batched
    /// `multi_get` lookup after checking pending overlay entries under one lock.
    pub fn try_multi_get_uncached(&self, keys: &[StorageKey]) -> Vec<Option<StorageItem>> {
        self.try_multi_get_inner(keys, true)
    }

    pub(super) fn try_multi_get_unobserved(&self, keys: &[StorageKey]) -> Vec<Option<StorageItem>> {
        self.try_multi_get_inner(keys, false)
    }

    fn try_multi_get_inner(&self, keys: &[StorageKey], observed: bool) -> Vec<Option<StorageItem>> {
        if keys.is_empty() {
            return Vec::new();
        }
        self.refresh_if_store_changed();

        let has_raw = self
            .shared
            .singleton_raw_prefix_mask
            .load(Ordering::Acquire)
            != 0
            || self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) != 0;
        let dict_non_empty = self.shared.dictionary_non_empty.load(Ordering::Acquire);
        if !has_raw && !dict_non_empty {
            let results = if let Some(fetched) = self.backing_multi_get(keys) {
                fetched
            } else if let Some(ref parent) = self.commit_parent {
                parent.try_multi_get_unobserved(keys)
            } else {
                vec![None; keys.len()]
            };
            if observed && let Some(observer) = self.current_access_observer() {
                for (key, result) in keys.iter().zip(&results) {
                    observer.on_read(key, result.is_some());
                }
            }
            return results;
        }

        let mut results = vec![None; keys.len()];
        let mut miss_indices = Vec::new();
        let mut miss_keys = Vec::new();

        // Match commit-side precedence: staged raw arenas (`singleton` > `owned` > `bulk`)
        // take priority over `dictionary` entries before falling back to backing store.
        let mut dict_check_indices = Vec::new();
        if has_raw {
            for (idx, key) in keys.iter().enumerate() {
                if let Some(item) = self.try_get_bulk_raw_state_root_entry(key) {
                    results[idx] = Some(item);
                } else {
                    dict_check_indices.push(idx);
                }
            }
        } else {
            dict_check_indices.extend(0..keys.len());
        }

        if dict_non_empty {
            let state = self.shared.inner.read();
            for idx in dict_check_indices {
                let key = &keys[idx];
                if let Some(trackable) = state.dictionary.get(key) {
                    if !matches!(trackable.state, TrackState::Deleted | TrackState::NotFound) {
                        results[idx] = Some(trackable.item.clone());
                    }
                } else {
                    miss_indices.push(idx);
                    miss_keys.push(key.clone());
                }
            }
        } else {
            for idx in dict_check_indices {
                miss_indices.push(idx);
                miss_keys.push(keys[idx].clone());
            }
        }
        if !miss_keys.is_empty() {
            if let Some(fetched) = self.backing_multi_get(&miss_keys) {
                for (idx, item) in miss_indices.into_iter().zip(fetched) {
                    results[idx] = item;
                }
            } else if let Some(ref parent) = self.commit_parent {
                for (idx, item) in miss_indices
                    .into_iter()
                    .zip(parent.try_multi_get_unobserved(&miss_keys))
                {
                    results[idx] = item;
                }
            }
        }

        if observed && let Some(observer) = self.current_access_observer() {
            for (key, result) in keys.iter().zip(&results) {
                observer.on_read(key, result.is_some());
            }
        }

        results
    }

    /// Gets an item from the cache.
    #[inline]
    pub fn get(&self, key: &StorageKey) -> Option<StorageItem> {
        let result = self.get_inner(key);
        if let Some(observer) = self.current_access_observer() {
            observer.on_read(key, result.is_some());
        }
        self.record_state_read_item(key, result.as_ref());
        result
    }

    /// Gets an item from the cache and ensures any non-deleted hit is tracked in
    /// the write dictionary (matching C# `DataCache.TryGet`).
    #[inline]
    pub fn get_tracked(&self, key: &StorageKey) -> Option<StorageItem> {
        let generation = self.refresh_if_store_changed();
        let (result, in_dictionary) = self.get_inner_status(key, generation);
        if !in_dictionary && let Some(ref item) = result {
            self.insert_read_track_if_missing(key, item, generation);
        }
        if let Some(observer) = self.current_access_observer() {
            observer.on_read(key, result.is_some());
        }
        self.record_state_read_item(key, result.as_ref());
        result
    }

    /// Ensures a non-deleted hit for `key` is tracked in this cache's write
    /// dictionary without re-notifying observers or state-read collectors.
    #[inline]
    pub fn promote_read_tracked_unobserved(&self, key: &StorageKey) {
        let generation = self.refresh_if_store_changed();
        let (result, in_dictionary) = self.get_inner_status(key, generation);
        if !in_dictionary && let Some(ref item) = result {
            self.insert_read_track_if_missing(key, item, generation);
        }
    }

    /// Returns the stored payload byte length without cloning the `StorageItem`
    /// or allocating on zero-copy backing stores.
    #[inline]
    pub fn get_value_len_unobserved(&self, key: &StorageKey) -> Option<usize> {
        self.with_value_bytes_unobserved(key, <[u8]>::len)
    }

    /// Gets an item from the cache without notifying the `StorageAccessObserver`.
    ///
    /// Used for cache-internal fee-sizing checks prior to recording a write.
    #[inline]
    pub fn get_unobserved(&self, key: &StorageKey) -> Option<StorageItem> {
        self.get_inner(key)
    }

    #[inline]
    fn get_inner(&self, key: &StorageKey) -> Option<StorageItem> {
        self.get_inner_status(key, self.refresh_if_store_changed())
            .0
    }

    #[inline]
    fn get_inner_status(&self, key: &StorageKey, generation: u64) -> (Option<StorageItem>, bool) {
        // Match commit-side precedence: staged raw writes (`singleton` > `owned` > `bulk`)
        // supersede `dictionary` entries for Ledger/StateRoot keys.
        if let Some(item) = self.try_get_bulk_raw_state_root_entry(key) {
            return (Some(item), false);
        }

        // Next check write cache
        if self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            let state = self.shared.inner.read();
            if let Some(trackable) = state.dictionary.get(key) {
                if trackable.state != TrackState::Deleted && trackable.state != TrackState::NotFound
                {
                    log_watched_storage_event(
                        "get",
                        "dictionary_hit",
                        key,
                        Some(trackable.state),
                        Some(trackable.state),
                        Some(&trackable.item),
                    );
                    return (Some(trackable.item.clone()), true);
                }
                log_watched_storage_event(
                    "get",
                    "dictionary_deleted",
                    key,
                    Some(trackable.state),
                    Some(trackable.state),
                    None,
                );
                return (None, true);
            }
        }

        // Check the sharded hot-key cache. It only ever retains values read
        // from committed backing state, so a hit needs no storage trip.
        if let Some(ref hot) = self.hot_key_cache
            && let Some(item) = hot.get(key)
        {
            self.notify_read_hooks(key, &item);
            log_watched_storage_event("get", "hot_key_cache_hit", key, None, None, Some(&item));
            return (Some(item), false);
        }

        // Fall back to backing store getter or direct parent cache delegation.
        // Observed speculative overlays read the shared parent without taking
        // an exclusive write lock to insert `TrackState::None` mirrors, avoiding
        // cross-thread lock contention and preventing speculative misses from
        // polluting the parent dictionary.
        let fetched = if self.has_backing_get() {
            self.backing_get(key)
        } else if let Some(ref parent) = self.commit_parent {
            if self.has_access_observer.load(Ordering::Relaxed) {
                parent.try_get_unobserved(key)
            } else {
                parent.get_unobserved(key)
            }
        } else {
            None
        };
        if let Some(item) = fetched {
            // A value just read from committed state is what the hot cache is
            // for. When it is retained there, the write dictionary keeps only
            // pending writes instead of mirroring every cold read.
            let retained_in_hot_cache = self.hot_key_cache.as_ref().is_some_and(|hot| {
                hot.insert_for_generation(generation, key.clone(), item.clone())
            });
            if !retained_in_hot_cache && self.config.track_reads_in_write_cache {
                self.insert_read_track_if_missing(key, &item, generation);
            }

            self.notify_read_hooks(key, &item);
            log_watched_storage_event("get", "store_get_hit", key, None, None, Some(&item));

            return (
                Some(item),
                !retained_in_hot_cache && self.config.track_reads_in_write_cache,
            );
        }

        log_watched_storage_event("get", "miss", key, None, None, None);

        (None, false)
    }

    #[inline]
    fn notify_read_hooks(&self, key: &StorageKey, item: &StorageItem) {
        if self.has_on_read.load(Ordering::Acquire)
            && let Some(hooks) = self.on_read.get()
        {
            let cloned: Vec<OnEntryDelegate> = hooks.read().clone();
            for handler in &cloned {
                handler(self, key, item);
            }
        }
    }

    /// Records `item` as `TrackState::None` in the write dictionary when not yet tracked.
    ///
    /// Mirrors C# `DataCache.TryGet` populating `_dictionary` on reads so subsequent
    /// `Storage.Find` + `Storage.Put` sequences share the live `Trackable.Item` cell.
    pub fn ensure_read_tracked(&self, key: &StorageKey, item: &StorageItem) {
        let generation = self.refresh_if_store_changed();
        if self.shared.dictionary_non_empty.load(Ordering::Acquire)
            && self.shared.inner.read().dictionary.contains_key(key)
        {
            return;
        }
        self.insert_read_track_if_missing(key, item, generation);
    }

    #[inline]
    fn insert_read_track_if_missing(&self, key: &StorageKey, item: &StorageItem, generation: u64) {
        // Explicitly tracked reads can outlive the parent's writes (e.g. after
        // a rollback). Inspect ancestors before locking the child. Parent merges
        // take the locks in parent-to-child order.
        let inherited_overlay = self.commit_parent.as_deref().is_some_and(|parent| {
            if Self::native_contract_bit(key.id).is_some() {
                return parent.clean_snapshot_for_contract(key.id).is_none();
            }
            let mut ancestor = Some(parent);
            while let Some(cache) = ancestor {
                if cache.contains_cached(key) {
                    return true;
                }
                ancestor = cache.commit_parent.as_deref();
            }
            false
        });
        let mut state = self.shared.inner.write();
        if self.shared.observed_generation.load(Ordering::Relaxed) != generation {
            return;
        }
        if state.dictionary.len() < self.config.max_entries && !state.dictionary.contains_key(key) {
            self.record_overlay_mirror(&mut state, key, inherited_overlay);
            state
                .dictionary
                .insert(key.clone(), Trackable::new(item.clone(), TrackState::None));
            self.shared
                .dictionary_non_empty
                .store(true, Ordering::Release);
        }
    }

    /// A raw StateRoot write can be read back into the dictionary before commit.
    /// Preserve its origin across the raw arena drain, including on prewarm.
    #[inline]
    fn record_overlay_mirror(&self, state: &mut InnerState, key: &StorageKey, inherited: bool) {
        if key.id == i32::MIN {
            let bit = Self::storage_key_raw_prefix_bit(key);
            if !inherited
                && (self.shared.bulk_raw_prefix_mask.load(Ordering::Relaxed)
                    | self
                        .shared
                        .singleton_raw_prefix_mask
                        .load(Ordering::Relaxed))
                    & bit
                    == 0
            {
                return;
            }
            state.state_root_dict_prefix_mask |= bit;
        } else if !inherited {
            return;
        }
        self.shared
            .overlay_mirrors_mask
            .fetch_or(Self::overlay_mirror_bit(key.id), Ordering::Release);
    }

    /// Reads the visible overlay item without consulting backing storage.
    #[inline]
    pub fn get_ref(&self, key: &StorageKey) -> Option<StorageItem> {
        self.refresh_if_store_changed();
        if let Some(item) = self.try_get_bulk_raw_state_root_entry(key) {
            return Some(item);
        }
        if self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            let state = self.shared.inner.read();
            if let Some(trackable) = state.dictionary.get(key)
                && trackable.state != TrackState::Deleted
                && trackable.state != TrackState::NotFound
            {
                return Some(trackable.item.clone());
            }
        }
        None
    }

    /// Gets all tracked items for persistence.
    pub fn tracked_items(&self) -> Vec<(StorageKey, Trackable)> {
        let state = self.shared.inner.read();
        state
            .dictionary
            .iter()
            .filter(|(_, trackable)| {
                matches!(
                    trackable.state,
                    TrackState::Added | TrackState::Changed | TrackState::Deleted
                )
            })
            .map(|(key, trackable)| (key.clone(), trackable.clone()))
            .collect()
    }

    /// Iterates over all modified entries (`Added`, `Changed`, `Deleted`) without cloning.
    pub fn for_each_tracked_change<F>(&self, mut f: F)
    where
        F: FnMut(&StorageKey, &StorageItem, TrackState),
    {
        let state = self.shared.inner.read();
        for (key, trackable) in &state.dictionary {
            if matches!(
                trackable.state,
                TrackState::Added | TrackState::Changed | TrackState::Deleted
            ) {
                f(key, &trackable.item, trackable.state);
            }
        }
    }

    /// Gets the change set.
    pub fn get_change_set(&self) -> Vec<StorageKey> {
        self.shared
            .inner
            .read()
            .dictionary
            .iter()
            .filter(|(_, trackable)| {
                matches!(
                    trackable.state,
                    TrackState::Added | TrackState::Changed | TrackState::Deleted
                )
            })
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Gets the configuration.
    pub fn config(&self) -> &DataCacheConfig {
        &self.config
    }

    /// Returns true if the sharded hot-key cache is enabled.
    pub fn has_hot_key_cache(&self) -> bool {
        self.hot_key_cache.is_some()
    }

    /// Gets hot-key cache statistics if that cache is enabled.
    pub fn hot_key_cache_stats(&self) -> Option<HotKeyCacheStatsSnapshot> {
        self.hot_key_cache
            .as_ref()
            .map(|cache| cache.stats_snapshot())
    }

    /// Clears the hot-key cache.
    pub fn clear_hot_key_cache(&self) {
        if let Some(ref cache) = self.hot_key_cache {
            cache.clear();
            debug!(target: "neo", "PersistenceDataCache hot-key cache cleared");
        }
    }

    /// Extracts all tracked changes as raw key-value pairs.
    pub fn extract_raw_changes(&self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        self.extract_raw_changes_excluding_contracts(&[])
    }

    /// Extracts all tracked changes except entries owned by `excluded_contract_id`.
    pub fn extract_raw_changes_excluding_contract(
        &self,
        excluded_contract_id: i32,
    ) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        self.extract_raw_changes_excluding_contracts(&[excluded_contract_id])
    }

    /// Extracts all tracked changes except entries owned by any contract id in `excluded_contract_ids`.
    pub fn extract_raw_changes_excluding_contracts(
        &self,
        excluded_contract_ids: &[i32],
    ) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        self.extract_raw_changes_filtered_into(excluded_contract_ids, &mut out);
        out
    }

    /// Extracts all tracked changes except entries owned by any contract id in
    /// `excluded_contract_ids` into a caller-supplied reusable buffer.
    pub fn extract_raw_changes_excluding_contracts_into(
        &self,
        excluded_contract_ids: &[i32],
        out: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) {
        self.extract_raw_changes_filtered_into(excluded_contract_ids, out);
    }

    /// Returns whether `key` currently exists in this cache's in-memory overlay
    /// (write dictionary or staged raw state-root writes) without querying the
    /// backing store.
    #[inline]
    #[must_use]
    pub fn contains_cached(&self, key: &StorageKey) -> bool {
        self.refresh_if_store_changed();
        if self
            .try_with_bulk_raw_state_root_entry(key, |_| ())
            .is_some()
        {
            return true;
        }
        if self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            let state = self.shared.inner.read();
            if let Some(trackable) = state.dictionary.get(key) {
                return trackable.state != TrackState::Deleted
                    && trackable.state != TrackState::NotFound;
            }
        }
        false
    }

    /// Returns whether any `STATE_ROOT_STORAGE_ID` (`i32::MIN`) entry with the
    /// given `prefix` byte is currently staged in this cache's overlay (dictionary,
    /// singleton, or bulk raw buffers).
    ///
    /// O(1) bitmask check used by batch sessions to avoid per-block `RawWriteIndex`
    /// probes when no preexisting state-root records exist in the snapshot.
    #[inline]
    #[must_use]
    pub fn has_state_root_prefix_staged(&self, prefix: u8) -> bool {
        let prefix_bit = 1u64 << (prefix & 63);
        if (self
            .shared
            .singleton_raw_prefix_mask
            .load(Ordering::Acquire)
            & prefix_bit)
            != 0
            || (self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) & prefix_bit) != 0
        {
            return true;
        }
        if !self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            return false;
        }
        let state = self.shared.inner.read();
        (state.state_root_dict_prefix_mask & prefix_bit) != 0
    }

    /// Returns whether a `STATE_ROOT_STORAGE_ID` (`i32::MIN`) entry encoded as
    /// `raw_key = [i32::MIN.to_le_bytes(), prefix, ...]` exists in this cache's
    /// in-memory overlay, avoiding `StorageKey` allocation on negative probes.
    #[inline]
    #[must_use]
    pub fn contains_state_root_key_cached(&self, prefix: u8, raw_key: &[u8]) -> bool {
        let prefix_bit = 1u64 << (prefix & 63);
        let singleton_maybe = (self
            .shared
            .singleton_raw_prefix_mask
            .load(Ordering::Acquire)
            & prefix_bit)
            != 0;
        let bulk_maybe =
            (self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) & prefix_bit) != 0;
        // Load dictionary_non_empty AFTER the raw masks (reversing commit_writable's
        // Release order) so an entry migrating from raw buffers to dictionary is never missed.
        let dict_non_empty = self.shared.dictionary_non_empty.load(Ordering::Acquire);
        if !dict_non_empty && !singleton_maybe && !bulk_maybe {
            return false;
        }
        let state = self.shared.inner.read();
        if !state.singleton_raw_writes.is_empty()
            && state
                .singleton_raw_writes
                .iter()
                .rev()
                .any(|(candidate, _)| candidate.as_slice() == raw_key)
        {
            return true;
        }
        let bulk_maybe =
            (self.shared.bulk_raw_prefix_mask.load(Ordering::Acquire) & prefix_bit) != 0;
        if bulk_maybe && state.lookup_bulk_or_owned_raw(raw_key).is_some() {
            return true;
        }
        if (state.state_root_dict_prefix_mask & prefix_bit) != 0
            && raw_key.len() > 4
            && let Some(trackable) = state
                .dictionary
                .get(&StorageKey::from_slice(i32::MIN, &raw_key[4..]))
        {
            return trackable.state != TrackState::Deleted
                && trackable.state != TrackState::NotFound;
        }
        false
    }

    fn extract_raw_changes_filtered_into(
        &self,
        excluded_contract_ids: &[i32],
        changes: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) {
        changes.clear();
        if !self.shared.dictionary_non_empty.load(Ordering::Acquire) {
            return;
        }
        let state = self.shared.inner.read();
        let dictionary_len = state.dictionary.len();
        // Allocate only when the first included change is observed so caches
        // containing solely excluded contracts do not allocate at all.
        let mut reserved = changes.capacity() > 0;
        for (key, trackable) in &state.dictionary {
            if excluded_contract_ids.contains(&key.id) {
                continue;
            }
            match trackable.state {
                TrackState::Added | TrackState::Changed => {
                    if !reserved {
                        changes.reserve(dictionary_len);
                        reserved = true;
                    }
                    changes.push((key.to_array(), Some(trackable.item.to_value())));
                }
                TrackState::Deleted => {
                    if !reserved {
                        changes.reserve(dictionary_len);
                        reserved = true;
                    }
                    changes.push((key.to_array(), None));
                }
                TrackState::None | TrackState::NotFound => {}
            }
        }
    }
}
