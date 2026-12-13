//! Signature and key helpers used by Neo cryptographic APIs.

mod ecdsa_compat;
mod ed25519;
mod secp256k1;
mod secp256r1;
#[cfg(test)]
mod tests;

pub use ecdsa_compat::{ECC, ECDsa};
pub use ed25519::Ed25519Crypto;
pub use secp256k1::Secp256k1Crypto;
pub use secp256r1::{NEOFS_ECDSA_SHA512_PREFIX, NEOFS_ECDSA_SHA512_SIGNATURE_LEN, Secp256r1Crypto};

use crate::ecc::is_supported_sec1_point;
use crate::{Crypto, ECCurve, HashAlgorithm};
use ::secp256k1::PublicKey as Secp256k1PublicKey;
use ecdsa_compat::verify_ecdsa_raw64_with_hash;

impl Crypto {
    /// Verifies ECDSA signature with secp256r1.
    #[must_use]
    pub fn verify_signature_secp256r1(data: &[u8], signature: &[u8], public_key: &[u8]) -> bool {
        ECDsa::verify(data, signature, public_key, ECCurve::Secp256r1).unwrap_or(false)
    }

    /// Verifies ECDSA signature with secp256k1.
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
                let mut pk = [0u8; 32];
                pk.copy_from_slice(public_key);
                Ed25519Crypto::verify(message, &sig, &pk).unwrap_or(false)
            }
            33 => {
                // Neo N3 uses secp256r1 exclusively — try it first.
                if Secp256r1Crypto::verify(message, &sig, public_key) == Ok(true) {
                    return true;
                }
                // secp256k1 fallback for non-Neo-N3 callers (placed after secp256r1).
                let mut pk = [0u8; 33];
                pk.copy_from_slice(public_key);
                Secp256k1Crypto::verify(message, &sig, &pk).unwrap_or(false)
            }
            64 | 65 => {
                if Secp256r1Crypto::verify(message, &sig, public_key) == Ok(true) {
                    return true;
                }

                if !is_supported_sec1_point(public_key) {
                    return false;
                }
                if let Ok(pk) = Secp256k1PublicKey::from_slice(public_key) {
                    let compressed = pk.serialize();
                    let mut buf = [0u8; 33];
                    buf.copy_from_slice(&compressed);
                    return Secp256k1Crypto::verify(message, &sig, &buf).unwrap_or(false);
                }
                false
            }
            _ => Secp256r1Crypto::verify(message, &sig, public_key).unwrap_or(false),
        }
    }
}
