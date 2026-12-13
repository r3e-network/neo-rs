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
}

impl BloomFilterKey for StorageKey {
    fn hash_for_bloom(&self) -> u64 {
        // Combine id and key bytes for hashing
        let id_bytes = self.id().to_le_bytes();
        let key_bytes = self.key();

        // Use xxh3 with a seed for consistent hashing
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        hasher.update(&id_bytes);
        hasher.update(key_bytes);
        hasher.digest()
    }
}
