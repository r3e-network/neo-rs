#![deny(unsafe_code)]
//! # Neo Crypto
//!
//! Cryptographic utilities for the Neo blockchain implementation.
//!
//! This crate provides cryptographic primitives required by Neo N3:
//!
//! ## Hash Functions
//! - **SHA-256**: Primary hash for transaction/block IDs
//! - **SHA-512**: Used in key derivation
//! - **RIPEMD-160**: Script hash computation (Hash160 = RIPEMD160(SHA256(data)))
//! - **Keccak-256**: Ethereum compatibility
//! - **Blake2b**: Alternative hash function
//!
//! ## Elliptic Curve Cryptography
//! - **secp256r1 (P-256/NIST)**: Primary curve for Neo N3 signatures
//! - **secp256k1**: Bitcoin/Ethereum compatibility
//! - **Ed25519**: EdDSA signatures
//!
//! ## Design Principles
//!
//! - **Security**: All random number generation uses `OsRng` (cryptographically secure)
//! - **Compatibility**: Matches C# Neo implementation behavior
//! - **Performance**: Optimized for blockchain operations
//!
//! ## Example
//!
//! ```rust
//! use neo_cryptography::{Crypto, HashAlgorithm};
//!
//! // Compute SHA-256 hash
//! let hash = Crypto::sha256(b"Hello, Neo!");
//!
//! // Compute Hash160 (RIPEMD160(SHA256(data)))
//! let script_hash = Crypto::hash160(b"contract script");
//! ```

/// Batch signature verification for high-throughput blockchain operations.
pub mod batch_verifier;
/// BIP-32 helper primitives.
pub mod bip32;
/// Bloom filter implementation for probabilistic set membership testing.
#[cfg(feature = "extra-hashes")]
pub mod bloom_filter;
/// BLS12-381 signature helpers for Neo (feature `bls`).
#[cfg(feature = "bls")]
pub mod bls12381;
/// Elliptic curve point and curve helpers.
pub mod ecc;
/// Encoding helpers used by Neo cryptographic APIs.
pub mod encoding;
/// Common error handling utilities for encoding operations.
mod encoding_utils;
pub mod error;
pub mod hash;
/// Merkle tree implementation for computing transaction and block payload roots.
pub mod merkle_tree;
/// Murmur3 hash helpers used by Neo runtime and native contracts.
#[cfg(feature = "extra-hashes")]
pub mod murmur;
pub mod named_curve_hash;
/// Neo N3 HF_Iara on-chain post-quantum signature verifiers
/// (Falcon-padded-1024, SQIsign-I p324_3, UOV-Is-pkc).
#[cfg(feature = "post-quantum")]
pub mod post_quantum;
/// Post-quantum cryptography (NIST FIPS 203 ML-KEM-768 and FIPS 204 ML-DSA-65).
#[cfg(feature = "pqc")]
pub mod pqc;
#[cfg(target_arch = "x86_64")]
mod shani;
/// Signature and key helpers used by Neo cryptographic APIs.
pub mod signature;

// Re-exports
pub use bip32::{Bip32Crypto, hmac_sha256};
#[cfg(feature = "extra-hashes")]
pub use bloom_filter::BloomFilter;
#[cfg(feature = "bls")]
pub use bls12381::Bls12381Crypto;
pub use ecc::{ECCurve, ECPoint};
pub use encoding::{Base58, Base64, Hex};
pub use error::{CryptoError, CryptoResult};
pub use hash::{Crypto, HashAlgorithm, Sha256Hasher, ct_hash_eq, ct_hash_slice_eq};
pub use merkle_tree::MerkleTree;
#[cfg(feature = "extra-hashes")]
pub use murmur::{murmur32, murmur128};
pub use named_curve_hash::NamedCurveHash;
/// Decoder error behind [`Hex::try_decode`], so callers never name the codec crate.
pub use neo_primitives::hex::FromHexError;
pub use signature::{ECC, ECDsa, NEOFS_ECDSA_SHA512_SIGNATURE_LEN, Secp256r1Crypto};
#[cfg(feature = "extra-curves")]
pub use signature::{Ed25519Crypto, Secp256k1Crypto};
/// Constant-time comparison primitives, re-exported so crates comparing
/// secrets never depend on `subtle` directly.
pub use subtle::{Choice, ConstantTimeEq};

#[cfg(test)]
mod tests {
    // Tests are inline within source files
}
