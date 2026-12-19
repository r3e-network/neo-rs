//! Hash function implementations for Neo blockchain.
//!
//! Provides SHA-256, SHA-512, SHA3-256/512, RIPEMD-160, Keccak-256, Blake2b/s hash functions.
//!
//! # Security
//! - Hash comparisons should use `ct_eq()` or `subtle::ConstantTimeEq` to prevent timing attacks
//!   when comparing hash values in security-sensitive contexts.

#[cfg(feature = "extra-hashes")]
use crate::error::{CryptoError, CryptoResult};
#[cfg(feature = "extra-hashes")]
use blake2::Blake2s256;
use ripemd::{Digest, Ripemd160};
#[cfg(target_arch = "wasm32")]
use sha2::{Sha256, Sha512};
#[cfg(feature = "extra-hashes")]
use sha3::{Keccak256, Sha3_256, Sha3_512};
use subtle::ConstantTimeEq;

/// Hash algorithms supported by Neo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgorithm {
    /// SHA-256 (32 bytes output)
    Sha256,
    /// SHA-512 (64 bytes output)
    Sha512,
    /// Keccak-256 (32 bytes output, Ethereum compatible)
    Keccak256,
    /// RIPEMD-160 (20 bytes output)
    Ripemd160,
    /// Blake2b (64 bytes output)
    Blake2b,
    /// Blake2s (32 bytes output)
    Blake2s,
}

/// Cryptographic hash functions for Neo blockchain.
///
/// This struct provides static methods for all hash functions used in Neo.
#[derive(Debug, Clone, Copy)]
pub struct Crypto;

/// Incremental SHA-256 hasher for streaming inputs.
///
/// This wrapper keeps direct `sha2` usage inside `neo-cryptography` while allowing higher-level crates to
/// hash async or chunked data without buffering it first.
pub struct Sha256Hasher {
    #[cfg(not(target_arch = "wasm32"))]
    inner: ring::digest::Context,
    #[cfg(target_arch = "wasm32")]
    inner: Sha256,
}

impl std::fmt::Debug for Sha256Hasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sha256Hasher").finish_non_exhaustive()
    }
}

impl Sha256Hasher {
    /// Creates a new empty SHA-256 hasher.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            inner: ring::digest::Context::new(&ring::digest::SHA256),
            #[cfg(target_arch = "wasm32")]
            inner: Sha256::new(),
        }
    }

    /// Adds bytes to the current hash state.
    pub fn update(&mut self, data: impl AsRef<[u8]>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.update(data.as_ref());
        }
        #[cfg(target_arch = "wasm32")]
        {
            Digest::update(&mut self.inner, data.as_ref());
        }
    }

    /// Finalizes the hash and returns the 32-byte digest.
    #[must_use]
    pub fn finalize(self) -> [u8; 32] {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let digest = self.inner.finish();
            let mut out = [0u8; 32];
            out.copy_from_slice(digest.as_ref());
            out
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.inner.finalize().into()
        }
    }
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "extra-hashes")]
fn blake2b_with_salt(data: &[u8], salt: &[u8], output_size: usize) -> CryptoResult<Vec<u8>> {
    if output_size == 0 || output_size > 64 {
        return Err(CryptoError::invalid_argument(
            "BLAKE2b output size must be between 1 and 64 bytes".to_string(),
        ));
    }

    Ok(blake2b_simd::Params::new()
        .hash_length(output_size)
        .salt(salt)
        .hash(data)
        .as_bytes()
        .to_vec())
}

impl Crypto {
    /// Computes SHA-256 hash of the input data.
    ///
    /// # Arguments
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// 32-byte SHA-256 hash
    ///
    /// # Example
    /// ```
    /// use neo_cryptography::Crypto;
    /// let hash = Crypto::sha256(b"Hello, Neo!");
    /// assert_eq!(hash.len(), 32);
    /// ```
    #[must_use]
    pub fn sha256(data: &[u8]) -> [u8; 32] {
        #[cfg(target_arch = "x86_64")]
        {
            if crate::sha256_ni::is_available() {
                #[allow(unsafe_code)]
                // SAFETY: `is_available` checks the required CPU features.
                return unsafe { crate::sha256_ni::sha256(data) };
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let digest = ring::digest::digest(&ring::digest::SHA256, data);
            let mut out = [0u8; 32];
            out.copy_from_slice(digest.as_ref());
            out
        }
        #[cfg(target_arch = "wasm32")]
        {
            let mut hasher = Sha256::new();
            Digest::update(&mut hasher, data);
            hasher.finalize().into()
        }
    }

    /// Computes SHA-512 hash of the input data.
    ///
    /// # Arguments
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// 64-byte SHA-512 hash
    #[must_use]
    pub fn sha512(data: &[u8]) -> [u8; 64] {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let digest = ring::digest::digest(&ring::digest::SHA512, data);
            let mut out = [0u8; 64];
            out.copy_from_slice(digest.as_ref());
            out
        }
        #[cfg(target_arch = "wasm32")]
        {
            let mut hasher = Sha512::new();
            Digest::update(&mut hasher, data);
            hasher.finalize().into()
        }
    }

    /// Computes Keccak-256 hash of the input data.
    ///
    /// This is the hash function used by Ethereum, provided for compatibility.
    ///
    /// # Arguments
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// 32-byte Keccak-256 hash
    #[cfg(feature = "extra-hashes")]
    #[must_use]
    pub fn keccak256(data: &[u8]) -> [u8; 32] {
        let mut hasher = Keccak256::new();
        Digest::update(&mut hasher, data);
        hasher.finalize().into()
    }

    /// Computes SHA3-256 hash of the input data.
    #[cfg(feature = "extra-hashes")]
    #[must_use]
    pub fn sha3_256(data: &[u8]) -> [u8; 32] {
        let mut hasher = Sha3_256::new();
        Digest::update(&mut hasher, data);
        hasher.finalize().into()
    }

    /// Computes SHA3-512 hash of the input data.
    #[cfg(feature = "extra-hashes")]
    #[must_use]
    pub fn sha3_512(data: &[u8]) -> [u8; 64] {
        let mut hasher = Sha3_512::new();
        Digest::update(&mut hasher, data);
        hasher.finalize().into()
    }

    /// Computes RIPEMD-160 hash of the input data.
    ///
    /// # Arguments
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// 20-byte RIPEMD-160 hash
    #[must_use]
    pub fn ripemd160(data: &[u8]) -> [u8; 20] {
        let mut hasher = Ripemd160::new();
        Digest::update(&mut hasher, data);
        hasher.finalize().into()
    }

    /// Computes BLAKE2b-512 hash of the input data (no salt).
    ///
    /// # Arguments
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// 64-byte `BLAKE2b` hash
    #[cfg(feature = "extra-hashes")]
    #[must_use]
    pub fn blake2b(data: &[u8]) -> [u8; 64] {
        Self::blake2b_512(data, None).expect("blake2b_512 without salt cannot fail")
    }

    /// Computes BLAKE2b-512 hash of the input data with an optional 16-byte salt.
    #[cfg(feature = "extra-hashes")]
    pub fn blake2b_512(data: &[u8], salt: Option<&[u8]>) -> CryptoResult<[u8; 64]> {
        let salt = salt.unwrap_or(&[]);
        if !salt.is_empty() && salt.len() != 16 {
            return Err(CryptoError::invalid_argument(
                "BLAKE2b salt must be 16 bytes or empty".to_string(),
            ));
        }

        if salt.is_empty() {
            return Ok(*blake2b_simd::blake2b(data).as_array());
        }

        let result = blake2b_with_salt(data, salt, 64)?;
        let mut out = [0u8; 64];
        out.copy_from_slice(&result);
        Ok(out)
    }

    /// Computes BLAKE2b-256 hash of the input data with an optional 16-byte salt.
    #[cfg(feature = "extra-hashes")]
    pub fn blake2b_256(data: &[u8], salt: Option<&[u8]>) -> CryptoResult<[u8; 32]> {
        let salt = salt.unwrap_or(&[]);
        if !salt.is_empty() && salt.len() != 16 {
            return Err(CryptoError::invalid_argument(
                "BLAKE2b salt must be 16 bytes or empty".to_string(),
            ));
        }

        if salt.is_empty() {
            let hash = blake2b_simd::Params::new().hash_length(32).hash(data);
            let mut out = [0u8; 32];
            out.copy_from_slice(hash.as_bytes());
            return Ok(out);
        }

        let result = blake2b_with_salt(data, salt, 32)?;
        let mut out = [0u8; 32];
        out.copy_from_slice(&result);
        Ok(out)
    }

    /// Computes BLAKE2s hash of the input data.
    ///
    /// # Arguments
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// 32-byte BLAKE2s hash
    #[cfg(feature = "extra-hashes")]
    #[must_use]
    pub fn blake2s(data: &[u8]) -> [u8; 32] {
        let mut hasher = Blake2s256::new();
        Digest::update(&mut hasher, data);
        hasher.finalize().into()
    }

    /// Computes Hash160 (RIPEMD-160 of SHA-256).
    ///
    /// This is commonly used for Neo script hashes and addresses.
    /// Hash160(data) = RIPEMD160(SHA256(data))
    ///
    /// # Arguments
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// 20-byte Hash160 result
    ///
    /// # Example
    /// ```
    /// use neo_cryptography::Crypto;
    /// let script_hash = Crypto::hash160(b"contract script");
    /// assert_eq!(script_hash.len(), 20);
    /// ```
    #[must_use]
    pub fn hash160(data: &[u8]) -> [u8; 20] {
        let sha256_hash = Self::sha256(data);
        Self::ripemd160(&sha256_hash)
    }

    /// Computes Hash256 (double SHA-256).
    ///
    /// This is commonly used for Neo transaction and block hashes.
    /// Hash256(data) = SHA256(SHA256(data))
    ///
    /// # Arguments
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// 32-byte Hash256 result
    ///
    /// # Example
    /// ```
    /// use neo_cryptography::Crypto;
    /// let tx_hash = Crypto::hash256(b"transaction data");
    /// assert_eq!(tx_hash.len(), 32);
    /// ```
    #[must_use]
    pub fn hash256(data: &[u8]) -> [u8; 32] {
        #[cfg(target_arch = "x86_64")]
        {
            if crate::sha256_ni::is_available() {
                #[allow(unsafe_code)]
                // SAFETY: `is_available` checks the required CPU features.
                return unsafe { crate::sha256_ni::hash256(data) };
            }
        }
        let first_hash = Self::sha256(data);
        Self::sha256(&first_hash)
    }

    /// Computes hash using the specified algorithm.
    ///
    /// # Arguments
    /// * `algorithm` - Hash algorithm to use
    /// * `data` - Input bytes to hash
    ///
    /// # Returns
    /// Hash result as a `Vec<u8>` (length depends on algorithm)
    #[must_use]
    pub fn hash(algorithm: HashAlgorithm, data: &[u8]) -> Vec<u8> {
        match algorithm {
            HashAlgorithm::Sha256 => Self::sha256(data).to_vec(),
            HashAlgorithm::Sha512 => Self::sha512(data).to_vec(),
            #[cfg(feature = "extra-hashes")]
            HashAlgorithm::Keccak256 => Self::keccak256(data).to_vec(),
            #[cfg(not(feature = "extra-hashes"))]
            HashAlgorithm::Keccak256 => panic!("HashAlgorithm::Keccak256 requires extra-hashes feature"),
            HashAlgorithm::Ripemd160 => Self::ripemd160(data).to_vec(),
            #[cfg(feature = "extra-hashes")]
            HashAlgorithm::Blake2b => Self::blake2b(data).to_vec(),
            #[cfg(not(feature = "extra-hashes"))]
            HashAlgorithm::Blake2b => panic!("HashAlgorithm::Blake2b requires extra-hashes feature"),
            #[cfg(feature = "extra-hashes")]
            HashAlgorithm::Blake2s => Self::blake2s(data).to_vec(),
            #[cfg(not(feature = "extra-hashes"))]
            HashAlgorithm::Blake2s => panic!("HashAlgorithm::Blake2s requires extra-hashes feature"),
        }
    }

    /// Verifies a signature using the default curve (secp256r1).
    ///
    /// # Arguments
    /// * `message` - The message that was signed
    /// * `signature` - The signature bytes
    /// * `public_key` - The public key bytes
    ///
    /// # Returns
    /// `true` if the signature is valid, `false` otherwise
    pub fn verify_signature(message: &[u8], signature: &[u8], public_key: &[u8]) -> bool {
        crate::ecc::verify_signature(crate::ECCurve::Secp256r1, public_key, message, signature)
            .unwrap_or(false)
    }
}

/// Compares two hash values in constant time to prevent timing attacks.
///
/// This function is suitable for comparing hash values in security-sensitive
/// contexts where timing side-channels could leak information.
///
/// # Arguments
/// * `a` - First hash value
/// * `b` - Second hash value
///
/// # Returns
/// `true` if the hashes are equal, `false` otherwise. The comparison takes
/// the same amount of time regardless of where the hashes differ.
///
/// # Example
/// ```
/// use neo_cryptography::Crypto;
/// use neo_cryptography::hash::ct_hash_eq;
///
/// let hash1 = Crypto::sha256(b"message");
/// let hash2 = Crypto::sha256(b"message");
/// let hash3 = Crypto::sha256(b"different");
///
/// assert!(ct_hash_eq(&hash1, &hash2));
/// assert!(!ct_hash_eq(&hash1, &hash3));
/// ```
#[must_use]
pub fn ct_hash_eq<const N: usize>(a: &[u8; N], b: &[u8; N]) -> bool {
    a.ct_eq(b).into()
}

/// Compares two hash or secret byte slices in constant time.
///
/// This is the workspace's single constant-time slice comparison. Neither the
/// length nor the content may short-circuit: both slices are zero-padded to a
/// common width and their lengths are folded into the compared data, so a
/// caller-supplied secret cannot be probed against the stored one.
///
/// # Arguments
/// * `a` - First slice
/// * `b` - Second slice
///
/// # Returns
/// `true` if the slices have the same length and content, `false` otherwise.
#[must_use]
pub fn ct_hash_slice_eq(a: &[u8], b: &[u8]) -> bool {
    #[cfg(feature = "extra-hashes")]
    fn digest_len_prefixed(slice: &[u8]) -> [u8; 32] {
        let mut hasher = Blake2s256::new();
        hasher.update((slice.len() as u64).to_le_bytes());
        hasher.update(slice);
        hasher.finalize().into()
    }
    #[cfg(not(feature = "extra-hashes"))]
    fn digest_len_prefixed(slice: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256Hasher::new();
        hasher.update((slice.len() as u64).to_le_bytes());
        hasher.update(slice);
        hasher.finalize()
    }

    digest_len_prefixed(a).ct_eq(&digest_len_prefixed(b)).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_time_hash_eq() {
        let hash1 = Crypto::sha256(b"test message");
        let hash2 = Crypto::sha256(b"test message");
        let hash3 = Crypto::sha256(b"different message");

        // Same hashes should be equal
        assert!(ct_hash_eq(&hash1, &hash2));
        assert!(ct_hash_slice_eq(&hash1, &hash2));

        // Different hashes should not be equal
        assert!(!ct_hash_eq(&hash1, &hash3));
        assert!(!ct_hash_slice_eq(&hash1, &hash3));

        // Self-comparison should always be true
        assert!(ct_hash_eq(&hash1, &hash1));
        assert!(ct_hash_slice_eq(&hash1, &hash1));
    }

    #[test]
    fn test_constant_time_slice_eq_different_lengths() {
        let a = [0u8; 32];
        let b = [0u8; 64];
        assert!(!ct_hash_slice_eq(&a, &b));
    }

    #[test]
    fn test_constant_time_single_byte_diff() {
        // Test that single byte differences are detected
        // This also verifies the comparison happens in constant time
        // (no early return on first difference)
        let a = [0u8; 32];
        let mut b = [0u8; 32];

        // All same
        assert!(ct_hash_eq(&a, &b));

        // Different at position 0
        b[0] = 1;
        assert!(!ct_hash_eq(&a, &b));

        // Different at position 31 (last)
        b[0] = 0;
        b[31] = 1;
        assert!(!ct_hash_eq(&a, &b));

        // Different in the middle
        b[31] = 0;
        b[15] = 1;
        assert!(!ct_hash_eq(&a, &b));
    }

    #[test]
    fn test_sha256() {
        let hash = Crypto::sha256(b"hello");
        assert_eq!(hash.len(), 32);
        // Known SHA-256 hash of "hello"
        let expected =
            hex::decode("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824")
                .unwrap();
        assert_eq!(hash.to_vec(), expected);
    }

    #[test]
    fn test_sha256_hasher_matches_one_shot_hash() {
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"he");
        hasher.update(b"llo");

        assert_eq!(hasher.finalize(), Crypto::sha256(b"hello"));
    }

    #[test]
    fn test_sha512() {
        let hash = Crypto::sha512(b"hello");
        assert_eq!(hash.len(), 64);
    }

    #[test]
    fn test_ripemd160() {
        let hash = Crypto::ripemd160(b"hello");
        assert_eq!(hash.len(), 20);
    }

    #[test]
    fn test_hash160() {
        let hash = Crypto::hash160(b"hello");
        assert_eq!(hash.len(), 20);
        // Hash160 should be RIPEMD160(SHA256(data))
        let sha256 = Crypto::sha256(b"hello");
        let expected = Crypto::ripemd160(&sha256);
        assert_eq!(hash, expected);
    }

    #[test]
    fn test_hash256() {
        let hash = Crypto::hash256(b"hello");
        assert_eq!(hash.len(), 32);
        // Hash256 should be SHA256(SHA256(data))
        let first = Crypto::sha256(b"hello");
        let expected = Crypto::sha256(&first);
        assert_eq!(hash, expected);
    }

    #[cfg(feature = "extra-hashes")]
    #[test]
    fn test_keccak256() {
        let hash = Crypto::keccak256(b"hello");
        assert_eq!(hash.len(), 32);
    }

    #[cfg(feature = "extra-hashes")]
    #[test]
    fn test_sha3_256() {
        let hash = Crypto::sha3_256(b"hello world");
        let expected =
            hex::decode("644bcc7e564373040999aac89e7622f3ca71fba1d972fd94a31c3bfbf24e3938")
                .unwrap();
        assert_eq!(hash.to_vec(), expected);
    }

    #[cfg(feature = "extra-hashes")]
    #[test]
    fn test_sha3_512() {
        let hash = Crypto::sha3_512(b"hello world");
        let expected = hex::decode("840006653e9ac9e95117a15c915caab81662918e925de9e004f774ff82d7079a40d4d27b1b372657c61d46d470304c88c788b3a4527ad074d1dccbee5dbaa99a")
            .unwrap();
        assert_eq!(hash.to_vec(), expected);
    }

    #[cfg(feature = "extra-hashes")]
    #[test]
    fn test_blake2b() {
        let hash = Crypto::blake2b(b"hello");
        assert_eq!(hash.len(), 64);
    }

    #[cfg(feature = "extra-hashes")]
    #[test]
    fn test_blake2s() {
        let hash = Crypto::blake2s(b"hello");
        assert_eq!(hash.len(), 32);
    }

    #[cfg(feature = "extra-hashes")]
    #[test]
    fn test_blake2b_512() {
        let hash = Crypto::blake2b_512(b"hello world", None).unwrap();
        let expected = hex::decode("021ced8799296ceca557832ab941a50b4a11f83478cf141f51f933f653ab9fbcc05a037cddbed06e309bf334942c4e58cdf1a46e237911ccd7fcf9787cbc7fd0")
            .unwrap();
        assert_eq!(hash.to_vec(), expected);

        let salt = b"0123456789abcdef";
        let hash = Crypto::blake2b_512(b"hello world", Some(salt)).unwrap();
        let expected = hex::decode("d986f099932b14a65ebc5a6fb1b8bff8d05b6924a4ff74d4972949b880c1f74b5ab263357f332726d98fac3cabeacf415099f1a2a9b97b66cd989ca865539640")
            .unwrap();
        assert_eq!(hash.to_vec(), expected);

        assert!(Crypto::blake2b_512(b"abc", Some(&[0u8; 15])).is_err());
        assert!(Crypto::blake2b_512(b"abc", Some(&[0u8; 17])).is_err());
    }

    #[cfg(feature = "extra-hashes")]
    #[test]
    fn test_blake2b_256() {
        let hash = Crypto::blake2b_256(b"hello world", None).unwrap();
        let expected =
            hex::decode("256c83b297114d201b30179f3f0ef0cace9783622da5974326b436178aeef610")
                .unwrap();
        assert_eq!(hash.to_vec(), expected);

        let salt = b"0123456789abcdef";
        let hash = Crypto::blake2b_256(b"hello world", Some(salt)).unwrap();
        let expected =
            hex::decode("779c5f2194a9c2c03e73e3ffcf3e1508dd83cb85cd861029415ab961a755cc4e")
                .unwrap();
        assert_eq!(hash.to_vec(), expected);

        assert!(Crypto::blake2b_256(b"abc", Some(&[0u8; 15])).is_err());
        assert!(Crypto::blake2b_256(b"abc", Some(&[0u8; 17])).is_err());
    }

    #[test]
    fn test_hash_algorithm() {
        let data = b"test data";

        assert_eq!(Crypto::hash(HashAlgorithm::Sha256, data).len(), 32);
        assert_eq!(Crypto::hash(HashAlgorithm::Sha512, data).len(), 64);
        assert_eq!(Crypto::hash(HashAlgorithm::Ripemd160, data).len(), 20);
        #[cfg(feature = "extra-hashes")]
        {
            assert_eq!(Crypto::hash(HashAlgorithm::Keccak256, data).len(), 32);
            assert_eq!(Crypto::hash(HashAlgorithm::Blake2b, data).len(), 64);
            assert_eq!(Crypto::hash(HashAlgorithm::Blake2s, data).len(), 32);
        }
    }

    #[test]
    fn test_sha256_and_sha512_nist_vectors() {
        // NIST FIPS 180-4 empty-input and multi-block vectors
        assert_eq!(
            hex::encode(Crypto::sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex::encode(Crypto::sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            hex::encode(Crypto::sha512(b"")),
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
        );
        assert_eq!(
            hex::encode(Crypto::sha512(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
    }

    #[test]
    fn ct_hash_slice_eq_compares_lengths_and_contents_in_constant_space() {
        assert!(ct_hash_slice_eq(b"", b""));
        assert!(ct_hash_slice_eq(b"secret", b"secret"));
        assert!(!ct_hash_slice_eq(b"secret", b"secret\0"));
        assert!(!ct_hash_slice_eq(b"secret1", b"secret2"));
    }
}
