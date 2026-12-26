//! Signature and key helpers used by Neo cryptographic APIs.

mod ecdsa_compat;
#[cfg(feature = "extra-curves")]
mod ed25519;
#[cfg(target_arch = "x86_64")]
mod p256_fast;
#[cfg(target_arch = "x86_64")]
mod p256_ifma;
#[cfg(feature = "extra-curves")]
mod secp256k1;
mod secp256r1;
#[cfg(all(test, feature = "extra-curves", feature = "extra-hashes"))]
mod tests;

pub use ecdsa_compat::{ECC, ECDsa};
#[cfg(feature = "extra-curves")]
pub use ed25519::Ed25519Crypto;
#[cfg(feature = "extra-curves")]
pub use secp256k1::Secp256k1Crypto;
#[cfg(all(test, feature = "extra-curves", feature = "extra-hashes"))]
use secp256r1::NEOFS_ECDSA_SHA512_PREFIX;
pub use secp256r1::{NEOFS_ECDSA_SHA512_SIGNATURE_LEN, Secp256r1Crypto};

#[cfg(feature = "extra-curves")]
use crate::ecc::is_supported_sec1_point;
use crate::{Crypto, ECCurve, HashAlgorithm};
use ecdsa_compat::verify_ecdsa_raw64_with_hash;

impl Crypto {
    /// Verifies ECDSA signature with secp256r1.
    #[must_use]
    pub fn verify_signature_secp256r1(data: &[u8], signature: &[u8], public_key: &[u8]) -> bool {
        ECDsa::verify(data, signature, public_key, ECCurve::Secp256r1).unwrap_or(false)
    }

    /// Verifies ECDSA signature with secp256k1.
    #[cfg(feature = "extra-curves")]
    #[must_use]
    pub fn verify_signature_secp256k1(data: &[u8], signature: &[u8], public_key: &[u8]) -> bool {
        ECDsa::verify(data, signature, public_key, ECCurve::Secp256k1).unwrap_or(false)
    }

    /// Verifies an ECDSA signature using the specified curve and hash algorithm.
    #[must_use]
    pub fn verify_signature_with_curve(
        data: &[u8],
        signature: &[u8],
        public_key: &[u8],
        curve: &ECCurve,
        hash_algorithm: HashAlgorithm,
    ) -> bool {
        if *curve == ECCurve::Ed25519 {
            return ECDsa::verify(data, signature, public_key, *curve).unwrap_or(false);
        }

        if signature.len() != 64 {
            return false;
        }

        let signature: [u8; 64] = match signature.try_into() {
            Ok(signature) => signature,
            Err(_) => return false,
        };

        verify_ecdsa_raw64_with_hash(data, &signature, public_key, *curve, hash_algorithm)
            .unwrap_or(false)
    }

    /// Verifies a signature against the supplied public key, inferring the curve where possible.
    #[must_use]
    pub fn verify_signature_bytes(message: &[u8], signature: &[u8], public_key: &[u8]) -> bool {
        if signature.len() != 64 {
            return false;
        }

        let mut sig = [0u8; 64];
        sig.copy_from_slice(signature);

        match public_key.len() {
            32 => {
                #[cfg(feature = "extra-curves")]
                {
                    let mut pk = [0u8; 32];
                    pk.copy_from_slice(public_key);
                    Ed25519Crypto::verify(message, &sig, &pk).unwrap_or(false)
                }
                #[cfg(not(feature = "extra-curves"))]
                {
                    false
                }
            }
            33 => {
                // Neo N3 uses secp256r1 exclusively — try it first.
                #[cfg(feature = "extra-curves")]
                {
                    if Secp256r1Crypto::verify(message, &sig, public_key) == Ok(true) {
                        return true;
                    }
                    // secp256k1 fallback for non-Neo-N3 callers (placed after secp256r1).
                    let mut pk = [0u8; 33];
                    pk.copy_from_slice(public_key);
                    Secp256k1Crypto::verify(message, &sig, &pk).unwrap_or(false)
                }
                #[cfg(not(feature = "extra-curves"))]
                {
                    Secp256r1Crypto::verify(message, &sig, public_key) == Ok(true)
                }
            }
            64 | 65 => {
                #[cfg(feature = "extra-curves")]
                {
                    if Secp256r1Crypto::verify(message, &sig, public_key) == Ok(true) {
                        return true;
                    }
                    if !is_supported_sec1_point(public_key) {
                        return false;
                    }
                    let message_hash = Crypto::sha256(message);
                    secp256k1::verify_secp256k1_digest(&message_hash, &sig, public_key)
                        .unwrap_or(false)
                }
                #[cfg(not(feature = "extra-curves"))]
                {
                    Secp256r1Crypto::verify(message, &sig, public_key) == Ok(true)
                }
            }
            _ => Secp256r1Crypto::verify(message, &sig, public_key).unwrap_or(false),
        }
    }
}
