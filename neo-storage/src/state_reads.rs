//! Block-scoped first-read storage capture compatible with neo-go `ReadTracker`.
//!
//! Only point reads that return an existing contract storage value are recorded
//! (`Get` / `TryGet` semantics); range scans (`Seek`/`Find`), fee-sizing length
//! probes and MPT state-root internal keys are excluded. The first observed value
//! for a key wins, matching the reference implementation's first-seen semantics.

use crate::types::{StorageItem, StorageKey};
use parking_lot::Mutex;
use std::collections::HashMap;

/// Neo storage table prefix byte for contract storage (`STStorage` / `PrefixType::Storage`).
pub const ST_STORAGE_PREFIX: u8 = 0x70;

/// Reserved internal `StorageKey` id for MPT state-root trie nodes (not contract storage).
pub const STATE_ROOT_INTERNAL_STORAGE_ID: i32 = i32::MIN;

const DEFAULT_SHARDS: usize = 16;

/// Builds the composite key used by NeoGo (`0x70 || contract_id_le4 || suffix`).
#[must_use]
pub fn composite_storage_key(key: &StorageKey) -> Vec<u8> {
    let suffix = key.suffix();
    let mut out = Vec::with_capacity(1 + 4 + suffix.len());
    out.push(ST_STORAGE_PREFIX);
    out.extend_from_slice(&key.id().to_le_bytes());
    out.extend_from_slice(suffix);
    out
}

#[inline]
fn shard_index(key: &StorageKey, shards: usize) -> usize {
    // Cheap deterministic spread over contract id + first suffix byte without hashing full key.
    let b0 = key.suffix().first().copied().unwrap_or(0) as u32;
    let mixed = (key.id() as u32)
        .wrapping_mul(0x9E37_79B1)
        .rotate_left(7)
        ^ b0.wrapping_mul(0x85EB_CA6B);
    (mixed as usize) & (shards - 1)
}

/// Collects first-seen `(storage_key -> value)` point reads for one block.
///
/// Safe to share across child `PersistenceDataCache` overlays and parallel readers;
/// repeat hits on already-recorded keys never allocate.
#[derive(Debug)]
pub struct BlockStateReadsCollector {
    shards: Vec<Mutex<HashMap<StorageKey, Vec<u8>>>>,
}

impl Default for BlockStateReadsCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockStateReadsCollector {
    /// Creates an empty collector with a fixed number of lock shards (power of two).
    #[must_use]
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(DEFAULT_SHARDS);
        for _ in 0..DEFAULT_SHARDS {
            shards.push(Mutex::new(HashMap::new()));
        }
        Self { shards }
    }

    /// Returns whether `key` belongs to the NeoGo-aligned `STStorage` read-set.
    ///
    /// Excludes internal MPT nodes, `LedgerContract` (non-`STStorage` in NeoGo),
    /// and native contract metadata/config keys that NeoGo serves from RAM caches
    /// (`PolicyCache`, `ManagementCache`, `NeoCache`, `OracleCache`, `NotaryCache`).
    #[inline]
    #[must_use]
    pub fn should_record(key: &StorageKey) -> bool {
        let id = key.id();
        let first = key.suffix().first().copied();
        match id {
            STATE_ROOT_INTERNAL_STORAGE_ID => false,
            // LedgerContract (-4): stored under non-STStorage prefixes in NeoGo.
            -4 => false,
            // PolicyContract (-7): served from RAM PolicyCache in NeoGo.
            -7 => false,
            // ContractManagement (-1): contract states (0x08) and min deploy fee (0x14)
            // are served from RAM ManagementCache in NeoGo.
            -1 => !matches!(first, Some(0x08 | 0x14)),
            // NeoToken (-5): registerPrice (0x0d), committee (0x0e),
            // voterRewardPerCommittee (0x17), and gasPerBlock (0x1d) live in NeoCache.
            -5 => !matches!(first, Some(0x0d | 0x0e | 0x17 | 0x1d)),
            // OracleContract (-9): price (0x05) lives in OracleCache.
            -9 => !matches!(first, Some(0x05)),
            // Notary (-10): maxNotValidBeforeDelta (0x0a) lives in NotaryCache.
            -10 => !matches!(first, Some(0x0a)),
            _ => true,
        }
    }

    /// Records a storage item value if present and not already seen in this block.
    #[inline]
    pub fn record_item(&self, key: &StorageKey, item: &StorageItem) {
        if !Self::should_record(key) {
            return;
        }
        let shard = &self.shards[shard_index(key, self.shards.len())];
        let mut map = shard.lock();
        if map.get(key).is_some() {
            return;
        }
        map.insert(key.clone(), item.value_bytes().into_owned());
    }

    /// Records raw value bytes for `key` if not already seen in this block.
    #[inline]
    pub fn record_bytes(&self, key: &StorageKey, value: &[u8]) {
        if !Self::should_record(key) {
            return;
        }
        let shard = &self.shards[shard_index(key, self.shards.len())];
        let mut map = shard.lock();
        if map.get(key).is_some() {
            return;
        }
        map.insert(key.clone(), value.to_vec());
    }

    /// Returns the number of distinct storage keys recorded so far.
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.lock().len()).sum()
    }

    /// Returns whether no keys have been recorded.
    pub fn is_empty(&self) -> bool {
        self.shards.iter().all(|s| s.lock().is_empty())
    }

    /// Consumes recorded entries into a deterministically sorted vector of
    /// `(composite_key, value)` byte pairs. Can only be called once effectively;
    /// subsequent calls drain empty maps.
    pub fn drain_sorted(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let total: usize = self.shards.iter().map(|s| s.lock().len()).sum();
        let mut out = Vec::with_capacity(total);
        for shard in &self.shards {
            let mut map = shard.lock();
            if map.is_empty() {
                continue;
            }
            for (key, value) in map.drain() {
                out.push((composite_storage_key(&key), value));
            }
        }
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_value_wins_and_non_storage_ids_are_excluded() {
        let collector = BlockStateReadsCollector::new();
        let key = StorageKey::new(42, vec![0x01, 0x02, 0x03]);
        collector.record_bytes(&key, &[0xAA, 0xBB]);
        collector.record_bytes(&key, &[0xCC]);
        collector.record_bytes(&StorageKey::new(i32::MIN, vec![0x01]), &[0xFF]);
        collector.record_bytes(&StorageKey::new(43, vec![0x09]), &[0x11]);

        let entries = collector.drain_sorted();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, vec![0x70, 42, 0, 0, 0, 0x01, 0x02, 0x03]);
        assert_eq!(entries[0].1, vec![0xAA, 0xBB]);
        assert_eq!(entries[1].0, vec![0x70, 43, 0, 0, 0, 0x09]);
    }

    #[test]
    fn filters_neogo_cached_native_keys_while_preserving_tracked_ones() {
        let collector = BlockStateReadsCollector::new();
        // Excluded native-cache / non-STStorage keys:
        for excluded in [
            StorageKey::new(i32::MIN, vec![0x01]),
            StorageKey::new(-4, vec![0x05, 0x01]),
            StorageKey::new(-7, vec![0x01]),
            StorageKey::new(-1, vec![0x08, 0x01]),
            StorageKey::new(-1, vec![0x14]),
            StorageKey::new(-5, vec![0x0d]),
            StorageKey::new(-5, vec![0x0e]),
            StorageKey::new(-5, vec![0x17, 0x02]),
            StorageKey::new(-5, vec![0x1d, 0x00, 0x00, 0x00, 0x00]),
            StorageKey::new(-9, vec![0x05]),
            StorageKey::new(-10, vec![0x0a]),
        ] {
            collector.record_bytes(&excluded, &[0x01]);
        }
        assert!(collector.is_empty());

        // Preserved native & user keys:
        let preserved = [
            StorageKey::new(-1, vec![0x0c, 0x00, 0x00, 0x00, 0x01]),
            StorageKey::new(-1, vec![0x0f]),
            StorageKey::new(-5, vec![0x01]),
            StorageKey::new(-5, vec![0x14, 0xaa]),
            StorageKey::new(-5, vec![0x21, 0x02]),
            StorageKey::new(-6, vec![0x0b]),
            StorageKey::new(-6, vec![0x14, 0xbb]),
            StorageKey::new(-9, vec![0x09]),
            StorageKey::new(-12, vec![0x00, 0x01]),
            StorageKey::new(1, vec![0x01]),
        ];
        for key in &preserved {
            collector.record_bytes(key, &[0x42]);
        }
        assert_eq!(collector.drain_sorted().len(), preserved.len());
    }
}
