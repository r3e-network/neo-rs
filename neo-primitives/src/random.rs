//! Cryptographically secure random byte generation.
//!
//! Single workspace owner of direct `rand`/`OsRng` usage for security-relevant
//! random material (nonces, challenges, keys). Higher-level crates call these
//! helpers instead of depending on `rand` themselves, so RNG policy has one
//! place to audit.

use rand::RngCore;
use rand::rngs::OsRng;

/// Fills `out` with cryptographically secure random bytes.
#[inline]
pub fn fill_bytes(out: &mut [u8]) {
    OsRng.fill_bytes(out);
}

/// Returns a random byte array of length `N`.
#[inline]
pub fn random_array<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    fill_bytes(&mut bytes);
    bytes
}

/// Returns a random little-endian `u32` (transaction nonces, node nonces).
#[inline]
#[must_use]
pub fn random_u32() -> u32 {
    u32::from_le_bytes(random_array::<4>())
}

/// Returns a random little-endian `u64` (consensus nonces).
#[inline]
#[must_use]
pub fn random_u64() -> u64 {
    u64::from_le_bytes(random_array::<8>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_values_differ() {
        assert_ne!(random_u32(), random_u32());
        assert_ne!(random_u64(), random_u64());
        assert_ne!(random_array::<8>(), random_array::<8>());
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        fill_bytes(&mut a);
        fill_bytes(&mut b);
        assert_ne!(a, b);
    }
}
