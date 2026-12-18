use crate::types::StorageKey;
use fastbloom::AtomicBloomFilter;

/// A concurrent negative-lookup bloom filter for read-cache membership testing.
///
/// This is deliberately separate from `neo_cryptography::BloomFilter`, which implements
/// Neo P2P protocol filter semantics.
#[derive(Debug)]
pub struct NegativeLookupBloom {
    filter: AtomicBloomFilter,
}

impl NegativeLookupBloom {
    /// Creates a new bloom filter with the specified capacity and false positive rate.
    ///
    /// Capacity is the expected number of elements.
    /// False positive rate should be between 0 and 1 (e.g., 0.01 for 1%).
    pub fn new(capacity: usize, false_positive_rate: f64) -> Self {
        let false_positive_rate = normalize_false_positive_rate(false_positive_rate);
        Self {
            filter: AtomicBloomFilter::with_false_pos(false_positive_rate)
                .expected_items(capacity.max(1)),
        }
    }

    /// Insert a key into the bloom filter using a pre-computed hash.
    pub fn insert_hash(&self, hash: u64) {
        self.filter.insert_hash(hash);
    }

    /// Check if a key might be in the set using a pre-computed hash.
    #[inline]
    pub fn might_contain_hash(&self, hash: u64) -> bool {
        self.filter.contains_hash(hash)
    }

    /// Clears the bloom filter.
    pub fn clear(&self) {
        self.filter.clear();
    }
}

fn normalize_false_positive_rate(false_positive_rate: f64) -> f64 {
    if !false_positive_rate.is_finite() || false_positive_rate <= 0.0 {
        return 0.01;
    }

    false_positive_rate.min(0.999_999)
}

/// Trait for keys that can be hashed for bloom filter operations.
pub trait BloomFilterKey {
    /// Hashes the key using xxh3 and returns the hash value.
    fn hash_for_bloom(&self) -> u64;

    /// Returns a coarse 64-bit namespace bitmask for fast O(1) raw-batch
    /// invalidation filtering (default matches all namespaces).
    #[inline]
    fn namespace_mask_bit(&self) -> u64 {
        u64::MAX
    }
}

/// Computes the 64-bit namespace bit for a serialized `StorageKey` byte slice
/// (`4-byte LE contract_id || suffix`), matching [`StorageKey::namespace_mask_bit`].
#[inline]
pub(crate) fn raw_storage_key_namespace_bit(raw_key: &[u8]) -> u64 {
    if raw_key.len() < 4 {
        return 1u64 << 63;
    }
    let id = i32::from_le_bytes([raw_key[0], raw_key[1], raw_key[2], raw_key[3]]);
    storage_key_namespace_bit(id, &raw_key[4..])
}

#[inline]
fn storage_key_namespace_bit(id: i32, suffix: &[u8]) -> u64 {
    if id == i32::MIN {
        // StateService / MPT namespace (`STATE_ROOT_STORAGE_ID`): partition by prefix byte
        // into bits 0..31 so uncached MPT nodes (`0xf0`) and state-root records (`0xcc`)
        // never collide with cached cursors or native contracts.
        let prefix = suffix.first().copied().unwrap_or(31);
        1u64 << (prefix & 31)
    } else if id == -4 {
        // Sub-partition `LedgerContract` (`id = -4`) so immutable append-only block/hash/tx
        // writes (`0x05`, `0x09`, `0x0B`) do not collide with the cached `CurrentBlock` (`0x0C`)
        // namespace bit (`35`), letting `ReadCache` skip invalidating bulk ledger batches in O(1).
        match suffix.first().copied() {
            Some(0x0C) => 1u64 << 35,
            Some(0x05) => 1u64 << 58,
            Some(0x09) => 1u64 << 59,
            Some(0x0B) => 1u64 << 60,
            _ => 1u64 << 61,
        }
    } else if (-26..=-1).contains(&id) {
        // Native contracts (`-1..=-26`, excluding `-4` sub-partitioned above): bits 32..57.
        let slot = (-id - 1) as u32;
        1u64 << (32 + slot)
    } else if (-32..=-27).contains(&id) {
        1u64 << 62
    } else {
        // User contracts: bit 63.
        1u64 << 63
    }
}

impl BloomFilterKey for StorageKey {
    #[inline]
    fn hash_for_bloom(&self) -> u64 {
        self.with_serialized_bytes(xxhash_rust::xxh3::xxh3_64)
    }

    #[inline]
    fn namespace_mask_bit(&self) -> u64 {
        storage_key_namespace_bit(self.id(), self.suffix())
    }
}
