//! Elliptic Curve Cryptography for Neo blockchain.
//!
//! Supports secp256r1 (P-256/NIST), secp256k1, and Ed25519 curves.
//!
//! # Security
//! - All point construction validates that the point lies on the specified curve
//!   to prevent invalid-curve attacks.
//! - Key material uses constant-time comparisons to prevent timing side-channels.
//! - Sensitive data is zeroized on drop to prevent memory disclosure.

mod curve;
mod ordering;
mod point;
#[cfg(test)]
mod tests;

pub use curve::ECCurve;
#[cfg(feature = "extra-curves")]
pub use ordering::{verify_ed25519, verify_signature_secp256k1};
pub use ordering::{generate_keypair, verify_signature, verify_signature_secp256r1};
pub use point::ECPoint;
pub(crate) use point::{
    cached_or_decompress_p256_uncompressed, cached_or_decompress_p256_verifying_key,
    is_supported_sec1_point,
};
