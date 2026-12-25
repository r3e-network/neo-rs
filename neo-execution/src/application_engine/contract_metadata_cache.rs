//! Process-wide cache of fully deserialized contract records.
//!
//! Loading a deployed contract from storage deserializes the whole record: the
//! contract id, the update counter, the NEF (including its CRC check over the
//! script) and the manifest. `ApplicationEngine::fetch_contract` performs that
//! work for every `LoadContract`, even though the bytes behind it rarely change.
//!
//! The engine keys deserialized records by store, contract id, hash, and
//! `update_counter`. ContractManagement increments the counter on every
//! `update`, so an upgrade automatically addresses a different key, while a
//! destroyed-and-redeployed contract is additionally removed by explicit
//! invalidation from the engine's mutation hooks.
//!
//! Only committed state may be published. The engine consults and fills this
//! cache exclusively while it has not yet mutated contract or policy state,
//! mirroring the existing block-wide native contract state cache. That keeps
//! speculative (uncommitted) metadata from a transaction that later faults out
//! of the process-wide map.

use crate::contract_state::ContractState;
use dashmap::DashMap;
use neo_primitives::UInt160;
use neo_primitives::codec::caching::cache_stats::{CacheCounters, CacheCountersSnapshot};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Maximum number of deserialized contract records retained process-wide.
///
/// Sizing rationale: the standard native contracts plus the typical number of
/// deployed contracts on a public network. Entries are `Arc`-shared and bounded
/// by the NEF script-size limit, so the bound also bounds retained memory.
pub const CONTRACT_METADATA_CACHE_CAPACITY: usize = 4096;

/// Cache key: a contract hash is only meaningful together with the contract ID
/// and update counter that produced its NEF and manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContractMetadataKey {
    /// Contract ID (`contract.id >= 0`, monotonic across destroy + redeploy).
    pub id: i32,
    /// Contract hash being loaded.
    pub hash: UInt160,
    /// `ContractState::update_counter` of the record the entry was built from.
    pub update_counter: u16,
}

impl ContractMetadataKey {
    /// Builds a key from a contract ID, hash, and its record update counter.
    pub fn new(id: i32, hash: UInt160, update_counter: u16) -> Self {
        Self {
            id,
            hash,
            update_counter,
        }
    }
}

/// Observation-only counters for the contract metadata cache.
#[derive(Debug, Default)]
pub(super) struct ContractMetadataCacheStats {
    counters: CacheCounters,
    invalidations: AtomicU64,
}

/// Point-in-time view of the contract metadata cache.
///
/// `Default` is the zero snapshot a caller uses when no cache is running, so a
/// missing cache and an idle cache stay distinguishable by the caller's own
/// presence flag rather than by guessed values.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContractMetadataCacheStatsSnapshot {
    /// Lookups served, missed, and entries dropped for the entry bound.
    pub counters: CacheCountersSnapshot,
    /// Entries removed because the contract was deployed, upgraded or destroyed.
    pub invalidations: u64,
    /// Resident entries at snapshot time.
    pub retained_entries: usize,
    /// Configured entry bound.
    pub capacity: usize,
}

impl ContractMetadataCacheStatsSnapshot {
    /// Fraction of lookups served from the cache.
    pub fn hit_rate(&self) -> f64 {
        self.counters.hit_rate()
    }
}

// Independently upgraded copies of one deployment can share all three
// ContractMetadataKey fields. Keep engine entries separate from public
// single-cache callers, even if a store identifier equals a memory id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum MetadataScope {
    Standalone,
    Store(usize),
    Memory(usize),
}

type ScopedMetadataKey = (MetadataScope, ContractMetadataKey);

/// Bounded concurrent map of deserialized contract records.
#[derive(Debug)]
pub struct ContractMetadataCache {
    entries: DashMap<ScopedMetadataKey, Arc<ContractState>>,
    epoch_entries: DashMap<(usize, u64, UInt160), Arc<ContractState>>,
    stats: ContractMetadataCacheStats,
    capacity: usize,
}

impl Default for ContractMetadataCache {
    fn default() -> Self {
        Self::new(CONTRACT_METADATA_CACHE_CAPACITY)
    }
}

impl ContractMetadataCache {
    /// Creates a cache bounded to `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: DashMap::new(),
            epoch_entries: DashMap::new(),
            stats: ContractMetadataCacheStats::default(),
            capacity: capacity.max(1),
        }
    }

    /// Fast-path lookup bound to a linearizable `(store_token, mvcc_epoch)` snapshot.
    #[inline]
    pub fn get_by_epoch(
        &self,
        store_token: usize,
        epoch: u64,
        hash: &UInt160,
    ) -> Option<Arc<ContractState>> {
        let cached = self.epoch_entries.get(&(store_token, epoch, *hash))?;
        let contract = Arc::clone(cached.value());
        drop(cached);
        self.stats.counters.record_hit();
        Some(contract)
    }

    /// Records a committed non-native contract under a linearizable MVCC snapshot epoch.
    pub fn insert_epoch(&self, store_token: usize, epoch: u64, contract: Arc<ContractState>) {
        if contract.id < 0 || store_token == 0 || epoch == 0 {
            return;
        }
        let key = (store_token, epoch, contract.hash);
        if self.epoch_entries.contains_key(&key) {
            return;
        }
        if self.epoch_entries.len() >= self.capacity {
            // Evict ~25% of entries instead of wiping the entire table on overflow.
            let target_evict = (self.capacity / 4).max(1);
            let stale: Vec<(usize, u64, UInt160)> = self
                .epoch_entries
                .iter()
                .take(target_evict)
                .map(|entry| *entry.key())
                .collect();
            for stale_key in stale {
                let _ = self.epoch_entries.remove(&stale_key);
            }
        }
        let _ = self.epoch_entries.insert(key, contract);
    }

    /// Looks up a record by contract ID, hash, and update counter.
    pub fn get(&self, id: i32, hash: &UInt160, update_counter: u16) -> Option<Arc<ContractState>> {
        self.get_in(MetadataScope::Standalone, id, hash, update_counter)
    }

    pub(super) fn get_in(
        &self,
        scope: MetadataScope,
        id: i32,
        hash: &UInt160,
        update_counter: u16,
    ) -> Option<Arc<ContractState>> {
        if id < 0 {
            return None;
        }
        let key = (scope, ContractMetadataKey::new(id, *hash, update_counter));
        match self.entries.get(&key) {
            Some(cached) => {
                let contract = Arc::clone(cached.value());
                drop(cached);
                self.stats.counters.record_hit();
                Some(contract)
            }
            None => {
                self.stats.counters.record_miss();
                None
            }
        }
    }

    /// Publishes a non-native record in this standalone cache.
    pub fn insert(&self, contract: Arc<ContractState>) {
        self.insert_in(MetadataScope::Standalone, contract);
    }

    pub(super) fn insert_in(&self, scope: MetadataScope, contract: Arc<ContractState>) {
        if contract.id < 0 {
            return;
        }
        let key = (
            scope,
            ContractMetadataKey::new(contract.id, contract.hash, contract.update_counter),
        );
        if self.entries.contains_key(&key) {
            return;
        }
        if self.entries.len() >= self.capacity {
            self.evict_one(&key);
        }
        // A concurrent insert may win the race; nothing is then retained twice.
        let _ = self.entries.insert(key, contract);
    }

    /// Removes every counter variant of `hash`.
    ///
    /// Called from the engine's deploy/update/destroy hooks so a contract that
    /// is destroyed and later redeployed at the same hash cannot observe the
    /// previous incarnation's metadata.
    pub fn invalidate(&self, hash: &UInt160) {
        let stale_epochs: Vec<(usize, u64, UInt160)> = self
            .epoch_entries
            .iter()
            .filter(|entry| entry.key().2 == *hash)
            .map(|entry| *entry.key())
            .collect();
        for key in stale_epochs {
            let _ = self.epoch_entries.remove(&key);
        }
        let stale: Vec<ScopedMetadataKey> = self
            .entries
            .iter()
            .filter(|entry| entry.key().1.hash == *hash)
            .map(|entry| *entry.key())
            .collect();
        if stale.is_empty() {
            return;
        }
        for key in stale {
            if self.entries.remove(&key).is_some() {
                self.stats.invalidations.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Drops every retained record.
    pub fn clear(&self) {
        let retained = self.entries.len();
        self.entries.clear();
        self.epoch_entries.clear();
        for _ in 0..retained {
            self.stats.invalidations.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Number of retained records.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true when no record is retained.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns a snapshot of the cache telemetry.
    pub fn stats_snapshot(&self) -> ContractMetadataCacheStatsSnapshot {
        ContractMetadataCacheStatsSnapshot {
            counters: self.stats.counters.snapshot(),
            invalidations: self.stats.invalidations.load(Ordering::Relaxed),
            retained_entries: self.entries.len(),
            capacity: self.capacity,
        }
    }

    /// Removes one resident entry that is not `incoming`.
    ///
    /// Eviction is arbitrary rather than ordered: the key already partitions
    /// entries by update counter, so old counters are the natural cold set and
    /// an exact order bookkeeping structure is not worth a second lock.
    fn evict_one(&self, incoming: &ScopedMetadataKey) {
        let victim = self
            .entries
            .iter()
            .find(|entry| entry.key() != incoming)
            .map(|entry| *entry.key());
        if let Some(victim) = victim
            && self.entries.remove(&victim).is_some()
        {
            self.stats.counters.record_eviction();
        }
    }
}

fn cache_enabled() -> bool {
    crate::env_flags::contract_metadata_cache_enabled()
}

/// Whether the process-wide metadata cache is enabled for this process.
pub(crate) fn contract_metadata_cache_enabled() -> bool {
    cache_enabled()
}

/// The single process-wide contract metadata cache instance.
static METADATA_CACHE: OnceLock<ContractMetadataCache> = OnceLock::new();

/// Returns the process-wide metadata cache, creating it on first use.
pub(crate) fn contract_metadata_cache() -> &'static ContractMetadataCache {
    METADATA_CACHE.get_or_init(ContractMetadataCache::default)
}

/// Returns the process-wide metadata cache only if it already exists.
///
/// Mutation hooks use this so an engine that never reads a cached record does
/// not allocate the shared cache while invalidating it.
pub(crate) fn initialized_contract_metadata_cache() -> Option<&'static ContractMetadataCache> {
    METADATA_CACHE.get()
}

/// Clears all entries from the process-wide contract metadata cache if initialized.
pub fn invalidate_global_contract_metadata_cache() {
    if let Some(cache) = initialized_contract_metadata_cache() {
        cache.clear();
    }
}

/// Returns a snapshot of the process-wide metadata cache telemetry.
///
/// `None` means the cache has never run in this process, which callers must
/// distinguish from a running cache that happens to be idle.
pub fn contract_metadata_cache_stats() -> Option<ContractMetadataCacheStatsSnapshot> {
    initialized_contract_metadata_cache().map(ContractMetadataCache::stats_snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract_state::NefFile;
    use crate::manifest::ContractManifest;

    fn contract(hash: UInt160, update_counter: u16, name: &str) -> Arc<ContractState> {
        let mut state = ContractState::new(
            update_counter as i32,
            hash,
            NefFile::new("test".to_string(), vec![0x40, 0x41]),
            ContractManifest::new(name.to_string()),
        );
        state.update_counter = update_counter;
        Arc::new(state)
    }

    fn hash(byte: u8) -> UInt160 {
        UInt160::from_bytes(&[byte; 20]).expect("hash")
    }

    #[test]
    fn upgrade_addresses_a_new_key_instead_of_the_stale_record() {
        let cache = ContractMetadataCache::new(8);
        let target = hash(1);
        cache.insert(contract(target, 0, "before"));

        let cached = cache.get(0, &target, 0).expect("counter 0 is cached");
        assert_eq!(cached.manifest.name, "before");

        // ContractManagement increments update_counter on every upgrade, so the
        // upgraded record is a different key and misses naturally.
        assert!(cache.get(1, &target, 1).is_none());
        cache.insert(contract(target, 1, "after"));
        assert_eq!(cache.get(1, &target, 1).unwrap().manifest.name, "after");
        assert_eq!(cache.get(0, &target, 0).unwrap().manifest.name, "before");

        let snapshot = cache.stats_snapshot();
        assert_eq!(
            snapshot.counters.hits, 3,
            "counter 0 twice and counter 1 once"
        );
        assert_eq!(
            snapshot.counters.misses, 1,
            "only the upgraded record missed"
        );
    }

    #[test]
    fn independent_upgrades_with_identical_keys_never_cross_scopes() {
        let cache = ContractMetadataCache::new(8);
        let target = hash(7);
        let variants = [
            (MetadataScope::Store(1), "main"),
            (MetadataScope::Store(2), "test"),
            (MetadataScope::Memory(1), "ram"),
            (MetadataScope::Memory(2), "other"),
        ];
        for (scope, name) in variants {
            assert!(cache.get_in(scope, 1, &target, 1).is_none());
            cache.insert_in(scope, contract(target, 1, name));
        }
        assert!(cache.get(1, &target, 1).is_none());
        for (scope, name) in variants {
            let record = cache.get_in(scope, 1, &target, 1).unwrap();
            assert_eq!(record.manifest.name, name);
        }
        cache.invalidate(&target);
        assert!(cache.is_empty());
        assert_eq!(cache.stats_snapshot().invalidations, variants.len() as u64);
    }

    #[test]
    fn explicit_invalidation_drops_every_counter_variant() {
        let cache = ContractMetadataCache::new(8);
        let target = hash(2);
        let other = hash(3);
        cache.insert(contract(target, 0, "v0"));
        cache.insert(contract(target, 1, "v1"));
        cache.insert(contract(other, 0, "other"));

        cache.invalidate(&target);

        assert!(cache.get(0, &target, 0).is_none());
        assert!(cache.get(1, &target, 1).is_none());
        assert!(cache.get(0, &other, 0).is_some());
        assert_eq!(cache.stats_snapshot().invalidations, 2);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn entry_bound_never_exceeds_capacity() {
        let cache = ContractMetadataCache::new(4);
        for byte in 0..10u8 {
            cache.insert(contract(hash(byte), 0, "bounded"));
        }

        let snapshot = cache.stats_snapshot();
        assert_eq!(snapshot.retained_entries, 4);
        assert_eq!(cache.len(), 4);
        assert_eq!(snapshot.capacity, 4);
        assert_eq!(snapshot.counters.evictions, 6);
    }

    #[test]
    fn identical_records_are_not_retained_twice() {
        let cache = ContractMetadataCache::new(4);
        let target = hash(4);
        cache.insert(contract(target, 0, "same"));
        cache.insert(contract(target, 0, "same"));

        assert_eq!(cache.len(), 1);
        assert_eq!(cache.stats_snapshot().counters.evictions, 0);
    }

    #[test]
    fn concurrent_lookups_share_one_record_allocation() {
        use std::sync::Barrier;
        use std::thread;

        let cache = ContractMetadataCache::new(16);
        let target = hash(5);
        cache.insert(contract(target, 0, "shared"));
        let barrier = Barrier::new(8);

        thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let barrier = &barrier;
                    let cache = &cache;
                    scope.spawn(move || {
                        barrier.wait();
                        cache.get(0, &target, 0).expect("shared record")
                    })
                })
                .collect();
            for handle in handles {
                let record = handle.join().expect("thread");
                assert_eq!(record.manifest.name, "shared");
                assert_eq!(record.update_counter, 0);
            }
        });

        assert_eq!(cache.stats_snapshot().counters.hits, 8);
    }

    #[test]
    fn clear_reports_every_dropped_entry() {
        let cache = ContractMetadataCache::new(8);
        cache.insert(contract(hash(6), 0, "a"));
        cache.insert(contract(hash(7), 0, "b"));
        cache.clear();

        assert!(cache.is_empty());
        assert_eq!(cache.stats_snapshot().invalidations, 2);
    }
}
