//! Thin transactional wrapper over `StoreCache` for explicit commit semantics.

use super::commit_profile::StoreCommitProfiler;
use super::data_cache::{DataCacheConfig, DataCacheResult};
use super::store::Store;
use super::store_snapshot::StoreSnapshot;
use super::{StoreCache, TrackState, Trackable};
use crate::types::StorageKey;
use std::sync::Arc;

/// Represents a write transaction over a store or snapshot.
#[derive(Debug)]
pub struct StoreTransaction {
    cache: StoreCache,
}

impl StoreTransaction {
    /// Creates a transaction bound to the provided store.
    pub fn from_store(store: Arc<dyn Store>, read_only: bool) -> Self {
        Self {
            cache: StoreCache::new_from_store(store, read_only),
        }
    }

    /// Creates a transaction backed by a snapshot.
    pub fn from_snapshot(snapshot: Arc<dyn StoreSnapshot>) -> Self {
        Self::from_snapshot_with_config(snapshot, DataCacheConfig::default())
    }

    /// Creates a transaction backed by a snapshot using a custom cache config.
    pub fn from_snapshot_with_config(
        snapshot: Arc<dyn StoreSnapshot>,
        config: DataCacheConfig,
    ) -> Self {
        Self {
            cache: StoreCache::new_from_snapshot_with_config(snapshot, config),
        }
    }

    /// Mutable access to the underlying cache for staged mutations.
    pub fn cache_mut(&mut self) -> &mut StoreCache {
        &mut self.cache
    }

    /// Immutable access to the underlying cache.
    pub fn cache(&self) -> &StoreCache {
        &self.cache
    }

    /// Attaches an observation-only profiler to the transaction commit.
    pub fn set_commit_profiler(&mut self, profiler: Option<Arc<dyn StoreCommitProfiler>>) {
        self.cache.set_commit_profiler(profiler);
    }

    /// Commits the transaction.
    pub fn commit(mut self) -> DataCacheResult {
        self.cache.try_commit_releasing_read_pin()
    }

    /// Commits the transaction, returning ownership of `self` alongside the error
    /// on failure so callers can inspect the staged snapshot during rollback.
    pub fn commit_or_keep(mut self) -> Result<(), Box<(Self, super::data_cache::DataCacheError)>> {
        // In-memory stores with infallible owned-entry commits (`MemoryStore`)
        // cannot fail mid-commit, so releasing our own exclusive read pin first
        // avoids cloning the entire pre-commit undo log on every block.
        let result = if self.cache.supports_infallible_owned_commit() {
            self.cache.try_commit_releasing_read_pin()
        } else {
            // Keep the MVCC read pin alive across fallible disk commits so a
            // failed commit still returns an intact pre-commit snapshot.
            self.cache.try_commit()
        };
        match result {
            Ok(()) => Ok(()),
            Err(err) => Err(Box::new((self, err))),
        }
    }
}

impl From<StoreTransaction> for StoreCache {
    fn from(tx: StoreTransaction) -> Self {
        tx.cache
    }
}

/// Helper to apply a tracked change set onto a transactional cache.
pub fn apply_tracked_items(cache: &mut StoreCache, tracked: Vec<(StorageKey, Trackable)>) {
    for (key, trackable) in tracked {
        match trackable.state {
            TrackState::Added => cache.add(key, trackable.item),
            TrackState::Changed => cache.update(key, trackable.item),
            TrackState::Deleted => cache.delete(key),
            TrackState::None | TrackState::NotFound => {}
        }
    }
}
