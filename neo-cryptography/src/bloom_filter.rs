use crate::error::{CryptoError, CryptoResult};
use crate::murmur::murmur32;
use bitvec::prelude::{BitVec, Lsb0};

const SEED_MULTIPLIER: u32 = 0xFBA4_C795;
type BloomBits = BitVec<u8, Lsb0>;

/// Probabilistic data structure for testing set membership.
///
/// Uses Murmur3 hashing with configurable hash function count and tweak value.
#[derive(Clone, Debug)]
pub struct BloomFilter {
    hash_functions: usize,
    bits: BloomBits,
    bit_size: usize,
    tweak: u32,
}

/// Defensive upper bound on bloom filter bit array size (`1 MiB` = 8,388,608 bits).
pub const MAX_BLOOM_BITS: usize = 1_048_576 * 8;
/// Defensive upper bound on bloom filter hash function count.
pub const MAX_BLOOM_HASH_FUNCTIONS: usize = 100;

impl BloomFilter {
    fn validate_params(bit_size: usize, hash_functions: usize) -> CryptoResult<()> {
        if hash_functions == 0 {
            return Err(CryptoError::invalid_argument(
                "Bloom filter hash function count must be greater than zero",
            ));
        }
        if hash_functions > MAX_BLOOM_HASH_FUNCTIONS {
            return Err(CryptoError::invalid_argument(format!(
                "Bloom filter hash function count {hash_functions} exceeds maximum {MAX_BLOOM_HASH_FUNCTIONS}"
            )));
        }
        if bit_size == 0 {
            return Err(CryptoError::invalid_argument(
                "Bloom filter bit array size must be greater than zero",
            ));
        }
        if bit_size > MAX_BLOOM_BITS {
            return Err(CryptoError::invalid_argument(format!(
                "Bloom filter bit array size {bit_size} exceeds maximum {MAX_BLOOM_BITS}"
            )));
        }
        Ok(())
    }

    /// Creates a new empty bloom filter with the given bit size, hash function count, and tweak.
    pub fn new(bit_size: usize, hash_functions: usize, tweak: u32) -> CryptoResult<Self> {
        Self::validate_params(bit_size, hash_functions)?;

        let byte_len = bit_size.div_ceil(8);
        Ok(Self {
            hash_functions,
            bits: BloomBits::from_vec(vec![0u8; byte_len]),
            bit_size,
            tweak,
        })
    }

    /// Creates a bloom filter pre-populated with the given bit array.
    pub fn with_bits(
        bit_size: usize,
        hash_functions: usize,
        tweak: u32,
        elements: &[u8],
    ) -> CryptoResult<Self> {
        Self::validate_params(bit_size, hash_functions)?;
        let mut bytes = vec![0u8; bit_size.div_ceil(8)];
        let copy_len = bytes.len().min(elements.len());
        bytes[..copy_len].copy_from_slice(&elements[..copy_len]);
        Ok(Self {
            hash_functions,
            bits: BloomBits::from_vec(bytes),
            bit_size,
            tweak,
        })
    }

    /// Inserts an element into the bloom filter.
    pub fn add(&mut self, element: &[u8]) {
        for hash_index in 0..self.hash_functions {
            let seed = bloom_seed(hash_index, self.tweak);
            self.set_bit(bit_index(self.bit_size, element, seed));
        }
    }

    /// Tests whether an element is possibly in the filter. May return false positives.
    #[must_use]
    pub fn check(&self, element: &[u8]) -> bool {
        for hash_index in 0..self.hash_functions {
            let seed = bloom_seed(hash_index, self.tweak);
            if !self.test_bit(bit_index(self.bit_size, element, seed)) {
                return false;
            }
        }
        true
    }

    /// Returns the size of the bit array.
    #[must_use]
    pub const fn bit_size(&self) -> usize {
        self.bit_size
    }

    /// Returns the number of hash functions used by this filter.
    #[must_use]
    pub fn hash_functions(&self) -> usize {
        self.hash_functions
    }

    /// Returns the tweak value used for seed generation.
    #[must_use]
    pub const fn tweak(&self) -> u32 {
        self.tweak
    }

    /// Returns a copy of the underlying bit array.
    #[must_use]
    pub fn bits(&self) -> Vec<u8> {
        self.bits.clone().into_vec()
    }

    fn set_bit(&mut self, index: usize) {
        self.bits.set(index, true);
    }

    fn test_bit(&self, index: usize) -> bool {
        self.bits.get(index).is_some_and(|bit| *bit)
    }
}

fn bit_index(bit_size: usize, element: &[u8], seed: u32) -> usize {
    (murmur32(element, seed) as usize) % bit_size
}

fn bloom_seed(hash_index: usize, tweak: u32) -> u32 {
    (hash_index as u32)
        .wrapping_mul(SEED_MULTIPLIER)
        .wrapping_add(tweak)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bloom_filter_new_rejects_excessive_bits_and_hash_functions() {
        assert!(BloomFilter::new(MAX_BLOOM_BITS + 1, 3, 0).is_err());
        assert!(BloomFilter::new(64, MAX_BLOOM_HASH_FUNCTIONS + 1, 0).is_err());
        assert!(BloomFilter::with_bits(MAX_BLOOM_BITS + 1, 3, 0, &[1, 2]).is_err());
    }
}
