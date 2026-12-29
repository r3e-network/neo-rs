//! Persistent state-root ingestion and progress tracking.

use super::StateRoot;
use super::commit_handlers::{
    PREFIX_STATE_ROOT, STATE_ROOT_STORAGE_ID, StateServiceError, deserialize_state_root_record,
    read_state_root_record, serialize_state_root_record, state_root_record_key,
    validated_state_root_record_key,
};
use super::state_root::CURRENT_VERSION;
use crate::state_service::StateStoreService;
use neo_execution::LedgerContract;
use neo_primitives::UInt256;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::data_cache::DataCacheConfig;
use neo_storage::persistence::store::Store;
use neo_storage::persistence::{PersistenceDataCache, ReadOnlyStore, SeekDirection, StoreCache};
use neo_storage::{StorageItem, StorageKey};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::warn;

/// Atomics encode `None` as `0` and `Some(idx)` as `u64::from(idx) + 1` so
/// `fetch_max` stays strictly monotonic across `None -> Some(0) -> Some(1) -> ...`.
const fn encode_root_index(index: Option<u32>) -> u64 {
    match index {
        Some(idx) => idx as u64 + 1,
        None => 0,
    }
}

fn decode_root_index(raw: u64) -> Option<u32> {
    raw.checked_sub(1).and_then(|v| u32::try_from(v).ok())
}

/// Progress cursor holding the highest state root this node computed and
/// committed locally. Only an actually committed block advances it, so recovery
/// may adopt the root it points at and nothing newer.
pub(crate) const PREFIX_LOCAL_ROOT_INDEX: u8 = 0xf2;
pub(crate) const PREFIX_VALIDATED_ROOT_INDEX: u8 = 0xf3;

/// Maximum number of future signed state roots buffered ahead of `local_root_index`,
/// matching C# `StateStore.MaxCacheCount = 100`.
const MAX_FUTURE_ROOT_CACHE: usize = 100;

/// Maximum number of buffered candidate state roots retained per future height.
const MAX_FUTURE_CANDIDATES_PER_HEIGHT: usize = 4;

struct BufferedFutureRoot {
    root: StateRoot,
    verified: bool,
}

enum DeferredBatchLocalRoot {
    Staged(u32),
    Unstaged(StateRoot),
}

/// Fast-path container for in-flight staged local roots and buffered future network roots:
/// keeps the common single-block staged entry in an inline slot without hashing or allocating,
/// spilling to `overflow` only if multiple heights are staged concurrently, and buffers
/// out-of-order signed roots in `future_roots` (mirroring C# `StateStore._cache`) without
/// ever writing unverified/pre-local network roots into `PREFIX_STATE_ROOT`.
#[derive(Default)]
struct StagedLocalRoots {
    latest: Option<(u32, UInt256)>,
    overflow: HashMap<u32, UInt256>,
    future_roots: BTreeMap<u32, Vec<BufferedFutureRoot>>,
    physical_batch_depth: usize,
    deferred_batch_local_roots: Vec<DeferredBatchLocalRoot>,
}

impl StagedLocalRoots {
    #[inline]
    fn insert(&mut self, index: u32, root_hash: UInt256) {
        match self.latest {
            None => self.latest = Some((index, root_hash)),
            Some((cur_idx, _)) if cur_idx == index => self.latest = Some((index, root_hash)),
            Some((cur_idx, cur_hash)) => {
                self.overflow.insert(cur_idx, cur_hash);
                self.latest = Some((index, root_hash));
            }
        }
    }

    #[inline]
    fn remove(&mut self, index: u32) -> Option<UInt256> {
        if let Some((cur_idx, cur_hash)) = self.latest
            && cur_idx == index
        {
            self.latest = None;
            return Some(cur_hash);
        }
        if self.overflow.is_empty() {
            return None;
        }
        self.overflow.remove(&index)
    }

    fn cache_future_root(&mut self, state_root: StateRoot, verified: bool) -> bool {
        if let Some(candidates) = self.future_roots.get_mut(&state_root.index) {
            if let Some(existing) = candidates
                .iter_mut()
                .find(|entry| entry.root.root_hash == state_root.root_hash)
            {
                if !existing.verified && verified {
                    *existing = BufferedFutureRoot {
                        root: state_root,
                        verified: true,
                    };
                    return true;
                }
                return false;
            }
            if verified {
                candidates.retain(|entry| entry.verified);
                if candidates.len() >= MAX_FUTURE_CANDIDATES_PER_HEIGHT {
                    return false;
                }
                candidates.push(BufferedFutureRoot {
                    root: state_root,
                    verified: true,
                });
                return true;
            }
            if candidates.iter().any(|entry| entry.verified)
                || candidates.len() >= MAX_FUTURE_CANDIDATES_PER_HEIGHT
            {
                return false;
            }
            candidates.push(BufferedFutureRoot {
                root: state_root,
                verified: false,
            });
            return true;
        }
        if self.future_roots.len() >= MAX_FUTURE_ROOT_CACHE {
            if verified
                && let Some(evict_key) = self
                    .future_roots
                    .iter()
                    .rev()
                    .find(|(_, entries)| entries.iter().all(|entry| !entry.verified))
                    .map(|(&key, _)| key)
            {
                self.future_roots.remove(&evict_key);
            } else {
                return false;
            }
        }
        self.future_roots.insert(
            state_root.index,
            vec![BufferedFutureRoot {
                root: state_root,
                verified,
            }],
        );
        true
    }

    fn drain_ready_future_roots(&mut self, up_to_index: u32) -> Vec<StateRoot> {
        if self.future_roots.is_empty() {
            return Vec::new();
        }
        let mut ready = Vec::new();
        while let Some(first_key) = self.future_roots.keys().next().copied() {
            if first_key > up_to_index {
                break;
            }
            if let Some(mut entries) = self.future_roots.remove(&first_key) {
                entries.sort_by_key(|entry| !entry.verified);
                ready.extend(entries.into_iter().map(|entry| entry.root));
            }
        }
        ready
    }

    #[cfg(test)]
    fn contains_key(&self, index: &u32) -> bool {
        self.latest.is_some_and(|(cur_idx, _)| cur_idx == *index)
            || self.overflow.contains_key(index)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.latest.is_none() && self.overflow.is_empty()
    }
}

/// Stores quorum-validated network roots and tracks locally committed roots.
///
/// Local and validated heights are deliberately independent: a signed root can
/// arrive before the corresponding block has been persisted locally. Progress
/// is durable even when a signed root arrives for an existing unsigned local
/// record, in which case the local record must remain intact: the signed one
/// is kept in a record of its own, which `getstateroot` serves.
pub struct StateRootStore {
    store: Arc<dyn Store>,
    store_cache: Arc<StoreCache>,
    settings: Arc<ProtocolSettings>,
    local_root_index: AtomicU64,
    validated_root_index: AtomicU64,
    reference_root_fetcher: Mutex<Option<Arc<dyn Fn(u32) -> Option<UInt256> + Send + Sync>>>,
    validated_root_sink:
        Mutex<Option<Arc<dyn Fn(crate::state_service::ValidatedRootPersisted) + Send + Sync>>>,
    /// Serializes root writers and holds the roots staged in live block
    /// snapshots; entries are consumed on commit or rollback. Combining both in
    /// one lock keeps staging and committing to a single acquisition.
    write_lock: Mutex<StagedLocalRoots>,
}

impl std::fmt::Debug for StateRootStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateRootStore")
            .field("network", &self.settings.network)
            .field(
                "local_root_index",
                &self.local_root_index.load(Ordering::Relaxed),
            )
            .field(
                "validated_root_index",
                &self.validated_root_index.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl StateRootStore {
    /// Creates a state-root store and recovers persisted root cursors.
    pub fn new(
        store: Arc<dyn Store>,
        store_cache: Arc<StoreCache>,
        settings: Arc<ProtocolSettings>,
    ) -> Result<Self, StateServiceError> {
        let local_index = recover_progress(&store_cache, PREFIX_LOCAL_ROOT_INDEX, false)?;
        let validated_index = recover_progress(&store_cache, PREFIX_VALIDATED_ROOT_INDEX, true)?;

        Ok(Self::with_progress(
            store,
            store_cache,
            settings,
            local_index,
            validated_index,
        ))
    }

    /// A rejected or interrupted restore has no publishable heights. Its
    /// importer explicitly reloads both cursors after verification or rollback.
    pub(crate) fn pending_import(
        store: Arc<dyn Store>,
        store_cache: Arc<StoreCache>,
        settings: Arc<ProtocolSettings>,
    ) -> Self {
        Self::with_progress(store, store_cache, settings, None, None)
    }

    fn with_progress(
        store: Arc<dyn Store>,
        store_cache: Arc<StoreCache>,
        settings: Arc<ProtocolSettings>,
        local_index: Option<u32>,
        validated_index: Option<u32>,
    ) -> Self {
        Self {
            store,
            store_cache,
            settings,
            local_root_index: AtomicU64::new(encode_root_index(local_index)),
            validated_root_index: AtomicU64::new(encode_root_index(validated_index)),
            reference_root_fetcher: Mutex::new(None),
            validated_root_sink: Mutex::new(None),
            write_lock: Mutex::new(StagedLocalRoots::default()),
        }
    }

    fn accept_local_root(&self, state_root: &StateRoot) -> bool {
        if state_root.version != CURRENT_VERSION || state_root.witness.is_some() {
            return false;
        }
        let Ok(Some(persisted)) = read_state_root_record(&self.store_cache, state_root.index)
        else {
            return false;
        };
        if persisted.version != state_root.version || persisted.root_hash != state_root.root_hash {
            return false;
        }
        if self
            .local_root_index_opt()
            .is_some_and(|current| state_root.index <= current)
        {
            return true;
        }

        // The canonical block pipeline stages the cursor atomically with the root.
        // Older embedders may still notify after committing only the root record;
        // retain their repairable fallback write instead of silently losing progress.
        let cursor_is_committed = read_progress(&self.store_cache, PREFIX_LOCAL_ROOT_INDEX)
            .ok()
            .flatten()
            .is_some_and(|index| index >= state_root.index);
        if !cursor_is_committed {
            let mut cache = lightweight_store_cache(self.store.clone(), false);
            if stage_progress(&cache, PREFIX_LOCAL_ROOT_INDEX, state_root.index).is_err()
                || cache.try_commit().is_err()
            {
                return false;
            }
        }
        self.local_root_index
            .fetch_max(encode_root_index(Some(state_root.index)), Ordering::AcqRel);
        true
    }

    /// Returns `(accepted, persisted)` for a validated network state root:
    /// - `(true, true)`: verified against the matching durable local root and persisted;
    /// - `(true, false)`: buffered in `future_roots` ahead of `local_root_index`;
    /// - `(false, false)`: rejected.
    fn accept_validated_root_status(&self, state_root: StateRoot) -> (bool, bool) {
        if state_root.version != CURRENT_VERSION || state_root.witness.is_none() {
            return (false, false);
        }
        if self
            .validated_root_index_opt()
            .is_some_and(|current| state_root.index <= current)
        {
            return (false, false);
        }
        // Invoke external reference_root_fetcher and cryptographic witness verification
        // without holding `self.write_lock`, avoiding re-entrant deadlocks and stalls
        // on concurrent block-commit staging.
        let fetcher = self.reference_root_fetcher.lock().clone();
        if let Some(expected) = fetcher.and_then(|fetch| fetch(state_root.index))
            && expected != state_root.root_hash
        {
            warn!(
                target: "neo::state_service",
                index = state_root.index,
                expected = %expected,
                actual = %state_root.root_hash,
                "rejecting state root that differs from the configured reference"
            );
            return (false, false);
        }

        // Mirror C# `StateStore.OnNewStateRoot`: a signed root ahead of our local
        // height is buffered in memory (up to `MaxCacheCount = 100`) and NEVER
        // persisted into `PREFIX_STATE_ROOT`. Once the local block commits, the
        // cached root is verified against the locally computed `StateRoot` and
        // promoted only if hashes match (a mismatched validator root is dropped
        // without ever aborting valid consensus block persistence).
        let local_opt = self.local_root_index_opt();
        if local_opt.is_none_or(|local| state_root.index > local) {
            let upper_bound = local_opt.map_or(MAX_FUTURE_ROOT_CACHE as u32, |local| {
                local.saturating_add(MAX_FUTURE_ROOT_CACHE as u32)
            });
            if state_root.index >= upper_bound {
                return (false, false);
            }
            let snapshot = lightweight_store_cache(self.store.clone(), true)
                .data_cache()
                .clone_cache();
            let Ok(current_ledger_index) = LedgerContract::new().current_index(&snapshot) else {
                // Corrupt tip must not look like genesis height 0 for root admission.
                return (false, false);
            };
            let verified = state_root.index <= current_ledger_index.saturating_add(1);
            if verified && !state_root.verify(&self.settings, &snapshot) {
                return (false, false);
            }

            let mut guard = self.write_lock.lock();
            if self
                .validated_root_index_opt()
                .is_some_and(|current| state_root.index <= current)
            {
                return (false, false);
            }
            let fresh_local = self.local_root_index_opt();
            if fresh_local.is_none_or(|local| state_root.index > local) {
                let fresh_upper = fresh_local.map_or(MAX_FUTURE_ROOT_CACHE as u32, |local| {
                    local.saturating_add(MAX_FUTURE_ROOT_CACHE as u32)
                });
                if state_root.index >= fresh_upper {
                    return (false, false);
                }
                return (guard.cache_future_root(state_root, verified), false);
            }
            // Local block committed while we checked: fall through to persist below.
            drop(guard);
        }

        let snapshot = lightweight_store_cache(self.store.clone(), true)
            .data_cache()
            .clone_cache();
        if !state_root.verify(&self.settings, &snapshot) {
            return (false, false);
        }

        let mut guard = self.write_lock.lock();
        if self
            .validated_root_index_opt()
            .is_some_and(|current| state_root.index <= current)
        {
            return (false, false);
        }

        let key = state_root_record_key(state_root.index);
        let mut cache = lightweight_store_cache(self.store.clone(), false);
        let Some(existing_item) = cache.get(&key) else {
            return (false, false);
        };
        let Some(existing) = deserialize_state_root_record(state_root.index, existing_item.value())
        else {
            return (false, false);
        };
        if existing.version != state_root.version || existing.root_hash != state_root.root_hash {
            warn!(
                target: "neo::state_service",
                index = state_root.index,
                local_root = %existing.root_hash,
                network_root = %state_root.root_hash,
                "dropping validated state root that mismatches locally computed root"
            );
            return (false, false);
        }

        // Preserve the unsigned local record intact under `PREFIX_STATE_ROOT` and
        // store the quorum-signed root under `PREFIX_VALIDATED_STATE_ROOT`, matching
        // C# `StateStore` (`ValidatedRootIndex <= LocalRootIndex`, local root immutable).
        let validated_key = validated_state_root_record_key(state_root.index);
        if cache.get(&validated_key).is_some() {
            return (false, false);
        }
        let item = StorageItem::from_bytes(serialize_state_root_record(&state_root));
        if cache.data_cache().try_add(validated_key, item).is_err() {
            return (false, false);
        }
        if self
            .validated_root_index_opt()
            .is_none_or(|current| current < state_root.index)
            && stage_progress(&cache, PREFIX_VALIDATED_ROOT_INDEX, state_root.index).is_err()
        {
            return (false, false);
        }
        if cache.try_commit().is_err() {
            return (false, false);
        }
        self.validated_root_index
            .fetch_max(encode_root_index(Some(state_root.index)), Ordering::AcqRel);
        let _ = guard.drain_ready_future_roots(state_root.index);
        (true, true)
    }

    fn promote_ready_future_roots(&self, ready: Vec<StateRoot>) {
        let mut persisted_indices = Vec::new();
        for cached in ready {
            let index = cached.index;
            let (_, persisted) = self.accept_validated_root_status(cached);
            if persisted {
                persisted_indices.push(index);
            }
        }
        if !persisted_indices.is_empty()
            && let Some(sink) = self.validated_root_sink.lock().clone()
        {
            for index in persisted_indices {
                sink(crate::state_service::ValidatedRootPersisted { index });
            }
        }
    }
}

impl StateStoreService for StateRootStore {
    fn on_new_state_root(&self, state_root: StateRoot) -> bool {
        self.on_new_state_root_status(state_root).0
    }

    fn on_new_state_root_status(&self, state_root: StateRoot) -> (bool, bool) {
        // Root records and monotonic progress share transactions. Serializing
        // writes under `write_lock` prevents an older concurrent notification from
        // overwriting a newer cursor; heavy verification runs before locking.
        if state_root.witness.is_none() {
            let ready = {
                let mut guard = self.write_lock.lock();
                if !self.accept_local_root(&state_root) {
                    return (false, false);
                }
                guard.drain_ready_future_roots(state_root.index)
            };
            self.promote_ready_future_roots(ready);
            (true, true)
        } else {
            self.accept_validated_root_status(state_root)
        }
    }

    fn set_validated_root_sink(
        &self,
        sink: Arc<dyn Fn(crate::state_service::ValidatedRootPersisted) + Send + Sync>,
    ) {
        *self.validated_root_sink.lock() = Some(sink);
    }

    fn begin_physical_batch(&self) {
        self.write_lock.lock().physical_batch_depth += 1;
    }

    fn finish_physical_batch(&self, committed: bool) {
        let ready = {
            let mut staged = self.write_lock.lock();
            staged.physical_batch_depth = staged.physical_batch_depth.saturating_sub(1);
            if staged.physical_batch_depth > 0 {
                return;
            }
            if !committed {
                staged.deferred_batch_local_roots.clear();
                return;
            }
            let deferred = std::mem::take(&mut staged.deferred_batch_local_roots);
            let mut highest: Option<u32> = None;
            for entry in deferred {
                match entry {
                    DeferredBatchLocalRoot::Staged(index) => {
                        self.local_root_index
                            .fetch_max(encode_root_index(Some(index)), Ordering::AcqRel);
                        highest = Some(highest.map_or(index, |cur| cur.max(index)));
                    }
                    DeferredBatchLocalRoot::Unstaged(root) => {
                        if self.accept_local_root(&root) {
                            highest = Some(highest.map_or(root.index, |cur| cur.max(root.index)));
                        }
                    }
                }
            }
            highest.map_or_default(|max_idx| staged.drain_ready_future_roots(max_idx))
        };
        if !ready.is_empty() {
            self.promote_ready_future_roots(ready);
        }
    }

    fn stage_local_root(&self, state_root: &StateRoot, snapshot: &PersistenceDataCache) -> bool {
        if state_root.version != CURRENT_VERSION || state_root.witness.is_some() {
            return false;
        }
        let mut staged_local_roots = self.write_lock.lock();
        if self
            .local_root_index_opt()
            .is_some_and(|current| state_root.index <= current)
        {
            return true;
        }
        if stage_progress_in_snapshot(snapshot, PREFIX_LOCAL_ROOT_INDEX, state_root.index).is_err()
        {
            return false;
        }
        staged_local_roots.insert(state_root.index, state_root.root_hash);
        true
    }

    fn stage_local_root_raw(&self, state_root: &StateRoot) -> Option<Option<(Vec<u8>, Vec<u8>)>> {
        if state_root.version != CURRENT_VERSION || state_root.witness.is_some() {
            return None;
        }
        let mut staged_local_roots = self.write_lock.lock();
        if self
            .local_root_index_opt()
            .is_some_and(|current| state_root.index <= current)
        {
            return Some(None);
        }
        staged_local_roots.insert(state_root.index, state_root.root_hash);
        let mut key = Vec::with_capacity(std::mem::size_of::<i32>() + 1);
        key.extend_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
        key.push(PREFIX_LOCAL_ROOT_INDEX);
        let value = u64::from(state_root.index).to_be_bytes().to_vec();
        Some(Some((key, value)))
    }

    fn on_local_root_committed(&self, state_root: &StateRoot) -> bool {
        if state_root.version != CURRENT_VERSION || state_root.witness.is_some() {
            return false;
        }
        let ready = {
            let mut staged_local_roots = self.write_lock.lock();
            if staged_local_roots.physical_batch_depth > 0 {
                if let Some(expected) = staged_local_roots.remove(state_root.index) {
                    if expected != state_root.root_hash {
                        return false;
                    }
                    staged_local_roots
                        .deferred_batch_local_roots
                        .push(DeferredBatchLocalRoot::Staged(state_root.index));
                } else {
                    staged_local_roots
                        .deferred_batch_local_roots
                        .push(DeferredBatchLocalRoot::Unstaged(state_root.clone()));
                }
                return true;
            }
            if let Some(expected) = staged_local_roots.remove(state_root.index) {
                if expected != state_root.root_hash {
                    return false;
                }
                self.local_root_index
                    .fetch_max(encode_root_index(Some(state_root.index)), Ordering::AcqRel);
            } else if !self.accept_local_root(state_root) {
                // Compatibility for direct embedders that do not use the canonical
                // precommit hook. This path retains the committed-record checks.
                return false;
            }
            staged_local_roots.drain_ready_future_roots(state_root.index)
        };
        self.promote_ready_future_roots(ready);
        true
    }

    fn on_local_roots_batch_committed(&self, state_roots: &[StateRoot]) -> bool {
        if state_roots.is_empty() {
            return true;
        }
        if state_roots
            .iter()
            .any(|sr| sr.version != CURRENT_VERSION || sr.witness.is_some())
        {
            return false;
        }
        let last = state_roots.last().expect("non-empty state_roots");
        let ready = {
            let mut staged_local_roots = self.write_lock.lock();
            if staged_local_roots.physical_batch_depth > 0 {
                let mut unstaged_last: Option<&StateRoot> = None;
                for state_root in state_roots {
                    if let Some(expected) = staged_local_roots.remove(state_root.index) {
                        if expected != state_root.root_hash {
                            return false;
                        }
                        staged_local_roots
                            .deferred_batch_local_roots
                            .push(DeferredBatchLocalRoot::Staged(state_root.index));
                    } else {
                        unstaged_last = Some(state_root);
                    }
                }
                if let Some(unstaged) = unstaged_last {
                    if !self.accept_local_root(unstaged) {
                        return false;
                    }
                    let ready = staged_local_roots.drain_ready_future_roots(unstaged.index);
                    drop(staged_local_roots);
                    self.promote_ready_future_roots(ready);
                }
                return true;
            }
            let mut last_was_staged = false;
            for state_root in state_roots {
                if let Some(expected) = staged_local_roots.remove(state_root.index) {
                    if expected != state_root.root_hash {
                        return false;
                    }
                    if state_root.index == last.index {
                        last_was_staged = true;
                    }
                }
            }
            if last_was_staged {
                self.local_root_index
                    .fetch_max(encode_root_index(Some(last.index)), Ordering::AcqRel);
            } else if !self.accept_local_root(last) {
                return false;
            }
            staged_local_roots.drain_ready_future_roots(last.index)
        };
        self.promote_ready_future_roots(ready);
        true
    }

    fn discard_staged_local_root(&self, index: u32) {
        self.write_lock.lock().remove(index);
    }

    fn reload_after_import(&self) -> Result<(), StateServiceError> {
        let mut staged = self.write_lock.lock();
        if staged.physical_batch_depth != 0 {
            return Err(StateServiceError::new(
                "cannot reload StateRoot progress during a physical batch",
            ));
        }
        // A raw restore bypasses the block hooks. Recover both heights from
        // one fresh view before publishing either, just as on a cold open.
        let snapshot = self
            .store
            .try_snapshot()
            .map_err(|e| StateServiceError::new(format!("open imported StateRoot view: {e}")))?;
        let cache = StoreCache::new_from_snapshot(snapshot);
        let local = recover_progress(&cache, PREFIX_LOCAL_ROOT_INDEX, false)?;
        let validated = recover_progress(&cache, PREFIX_VALIDATED_ROOT_INDEX, true)?;
        // Never promote a future vote from the old chain. Unlike live block
        // commits, rollback can move either cursor backwards or clear it.
        *staged = StagedLocalRoots::default();
        self.store_cache.data_cache().clear_hot_key_cache();
        self.local_root_index
            .store(encode_root_index(local), Ordering::Release);
        self.validated_root_index
            .store(encode_root_index(validated), Ordering::Release);
        Ok(())
    }

    fn local_root_index(&self) -> u64 {
        u64::from(self.local_root_index_opt().unwrap_or(0))
    }

    fn local_root_index_opt(&self) -> Option<u32> {
        decode_root_index(self.local_root_index.load(Ordering::Acquire))
    }

    fn validated_root_index(&self) -> u64 {
        u64::from(self.validated_root_index_opt().unwrap_or(0))
    }

    fn validated_root_index_opt(&self) -> Option<u32> {
        decode_root_index(self.validated_root_index.load(Ordering::Acquire))
    }

    fn set_reference_root_fetcher(
        &self,
        fetcher: Arc<dyn Fn(u32) -> Option<UInt256> + Send + Sync>,
    ) {
        *self.reference_root_fetcher.lock() = Some(fetcher);
    }

    fn flush(&self) {
        // Ingestion uses short-lived StoreCache transactions; there is no
        // additional pending write transaction owned by this service.
        self.store.flush();
    }
}

fn progress_key(prefix: u8) -> StorageKey {
    StorageKey::create(STATE_ROOT_STORAGE_ID, prefix)
}

/// Highest validator-signed root recorded in this snapshot. Earlier
/// heights can have gaps and must be checked individually.
pub fn read_validated_root_cursor(cache: &StoreCache) -> Result<Option<u32>, StateServiceError> {
    read_progress(cache, PREFIX_VALIDATED_ROOT_INDEX)
}

fn read_progress(cache: &StoreCache, prefix: u8) -> Result<Option<u32>, StateServiceError> {
    let Some(item) = cache.get(&progress_key(prefix)) else {
        return Ok(None);
    };
    let bytes: [u8; 8] = item.value().try_into().map_err(|_| {
        StateServiceError::new(format!(
            "malformed persisted state-root progress record 0x{prefix:02x}"
        ))
    })?;
    let index = u64::from_be_bytes(bytes);
    let index = u32::try_from(index).map_err(|_| {
        StateServiceError::new(format!(
            "persisted state-root progress record 0x{prefix:02x} exceeds u32 heights"
        ))
    })?;
    Ok(Some(index))
}

fn stage_progress(cache: &StoreCache, prefix: u8, index: u32) -> Result<(), String> {
    stage_progress_in_snapshot(cache.data_cache(), prefix, index)
}

fn stage_progress_in_snapshot(
    snapshot: &PersistenceDataCache,
    prefix: u8,
    index: u32,
) -> Result<(), String> {
    let mut key = Vec::with_capacity(std::mem::size_of::<i32>() + 1);
    key.extend_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
    key.push(prefix);
    let value = u64::from(index).to_be_bytes().to_vec();
    snapshot
        .stage_bulk_raw_singleton_write(key, value)
        .map_err(|error| error.to_string())
}

pub(crate) fn lightweight_store_cache(store: Arc<dyn Store>, read_only: bool) -> StoreCache {
    StoreCache::new_from_store_with_config(
        store,
        read_only,
        DataCacheConfig {
            enable_hot_key_cache: false,
            track_reads_in_write_cache: false,
            ..DataCacheConfig::default()
        },
    )
}

fn recover_progress(
    cache: &StoreCache,
    progress_prefix: u8,
    validated: bool,
) -> Result<Option<u32>, StateServiceError> {
    if let Some(index) = read_progress(cache, progress_prefix)? {
        let record = if validated {
            match super::commit_handlers::read_validated_state_root_record(cache, index)
                .map_err(StateServiceError::new)?
            {
                Some(r) => Some(r),
                None => read_state_root_record(cache, index)
                    .map_err(StateServiceError::new)?
                    .filter(|r| r.witness.is_some()),
            }
        } else {
            read_state_root_record(cache, index).map_err(StateServiceError::new)?
        }
        .ok_or_else(|| {
            StateServiceError::new(format!(
                "state-root progress 0x{progress_prefix:02x} references missing height {index}"
            ))
        })?;
        if record.version != CURRENT_VERSION {
            return Err(StateServiceError::new(format!(
                "state-root progress 0x{progress_prefix:02x} references unsupported version at height {index}"
            )));
        }
        return Ok(Some(index));
    }

    // If the node has an explicit local cursor (modern format) and is querying validated
    // progress, there are no legacy pre-cursor validated entries in `PREFIX_STATE_ROOT`:
    // check `PREFIX_VALIDATED_STATE_ROOT` in O(1) and return None without scanning history.
    if validated && read_progress(cache, PREFIX_LOCAL_ROOT_INDEX)?.is_some() {
        let vprefix = StorageKey::new(
            STATE_ROOT_STORAGE_ID,
            vec![super::commit_handlers::PREFIX_VALIDATED_STATE_ROOT],
        );
        for (key, item) in
            ReadOnlyStore::seek_limited(cache, Some(&vprefix), None, SeekDirection::Backward, 16)
        {
            let raw = key.key();
            if raw.len() == 5 && raw[0] == super::commit_handlers::PREFIX_VALIDATED_STATE_ROOT {
                let index = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]);
                if deserialize_state_root_record(index, item.value())
                    .is_some_and(|r| r.version == CURRENT_VERSION && r.witness.is_some())
                {
                    return Ok(Some(index));
                }
            }
        }
        return Ok(None);
    }

    // Bounded backward seek recovery for legacy databases written before explicit
    // progress cursors existed.
    const BATCH: usize = 64;
    let prefix = StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_STATE_ROOT]);
    let mut cursor: Option<StorageKey> = None;
    loop {
        let rows = ReadOnlyStore::seek_limited(
            cache,
            Some(&prefix),
            cursor.as_ref(),
            SeekDirection::Backward,
            BATCH,
        );
        let row_count = rows.len();
        for (key, item) in rows {
            let raw = key.key();
            if raw.len() == 5 && raw[0] == PREFIX_STATE_ROOT {
                let index = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]);
                let record =
                    deserialize_state_root_record(index, item.value()).ok_or_else(|| {
                        StateServiceError::new(format!(
                            "malformed persisted state-root record at height {index}"
                        ))
                    })?;
                if record.version != CURRENT_VERSION {
                    return Err(StateServiceError::new(format!(
                        "unsupported persisted state-root version at height {index}"
                    )));
                }
                if record.witness.is_some() == validated {
                    return Ok(Some(index));
                }
            }
            cursor = Some(key);
        }
        if row_count < BATCH {
            break;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
