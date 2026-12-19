#[cfg(feature = "extra-curves")]
use super::ed25519::Ed25519Crypto;
#[cfg(feature = "extra-curves")]
use super::secp256k1::{Secp256k1Crypto, verify_secp256k1_digest};
use super::secp256r1::Secp256r1Crypto;
#[cfg(feature = "extra-hashes")]
use crate::ecc::is_supported_sec1_point;
use crate::error::CryptoError;
use crate::{Crypto, CryptoResult, ECCurve, ECPoint, HashAlgorithm};
#[cfg(feature = "extra-hashes")]
use core::convert::TryFrom;
#[cfg(feature = "extra-hashes")]
use p256::{
    PublicKey as P256PublicKey,
    ecdsa::{Signature, VerifyingKey, signature::hazmat::PrehashVerifier},
};

pub(super) fn verify_ecdsa_raw64_with_hash(
    data: &[u8],
    signature: &[u8; 64],
    public_key: &[u8],
    curve: ECCurve,
    hash_algorithm: HashAlgorithm,
) -> CryptoResult<bool> {
    match (curve, hash_algorithm) {
        #[cfg(all(feature = "extra-curves", feature = "extra-hashes"))]
        (ECCurve::Secp256k1, HashAlgorithm::Keccak256) => {
            let hash = Crypto::keccak256(data);
            verify_secp256k1_digest(&hash, signature, public_key)
        }
        #[cfg(feature = "extra-hashes")]
        (ECCurve::Secp256r1, HashAlgorithm::Keccak256) => {
            if !is_supported_sec1_point(public_key) {
                return Err(CryptoError::invalid_key(
                    "Invalid public key: unsupported secp256r1 SEC1 encoding",
                ));
            }
            let public_key = P256PublicKey::from_sec1_bytes(public_key)
                .map_err(|e| CryptoError::invalid_key(format!("Invalid public key: {e}")))?;
            let verifying_key = VerifyingKey::from(public_key);
            let signature = Signature::try_from(signature.as_slice())
                .map_err(|e| CryptoError::invalid_signature(format!("Invalid signature: {e}")))?;
            let hash = Crypto::keccak256(data);
            Ok(verifying_key.verify_prehash(&hash, &signature).is_ok())
        }
        #[cfg(feature = "extra-curves")]
        (ECCurve::Secp256k1, HashAlgorithm::Sha256) => {
            let hash = Crypto::sha256(data);
            verify_secp256k1_digest(&hash, signature, public_key)
        }
        (ECCurve::Secp256r1, HashAlgorithm::Sha256) => {
            Secp256r1Crypto::verify(data, signature, public_key)
        }
        (ECCurve::Ed25519, _) => Err(CryptoError::invalid_argument(
            "Ed25519 is not an ECDSA curve",
        )),
        (_, other) => Err(CryptoError::invalid_argument(format!(
            "Unsupported ECDSA hash algorithm: {other:?}"
        ))),
    }
}

/// ECDSA operations wrapper.
#[derive(Debug, Clone, Copy)]
pub struct ECDsa;

impl ECDsa {
    /// Signs data with ECDSA.
    pub fn sign(data: &[u8], private_key: &[u8; 32], curve: ECCurve) -> CryptoResult<[u8; 64]> {
        match curve {
            #[cfg(feature = "extra-curves")]
            ECCurve::Secp256k1 => Secp256k1Crypto::sign(data, private_key),
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Secp256k1 => Err(CryptoError::invalid_argument(
                "secp256k1 support requires extra-curves feature",
            )),
            ECCurve::Secp256r1 => {
                let digest = Crypto::sha256(data);
                Secp256r1Crypto::sign_prehash(&digest, private_key)
            }
            #[cfg(feature = "extra-curves")]
            ECCurve::Ed25519 => Ed25519Crypto::sign(data, private_key),
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Ed25519 => Err(CryptoError::invalid_argument(
                "Ed25519 support requires extra-curves feature",
            )),
        }
    }

    /// Verifies ECDSA signature.
    pub fn verify(
        data: &[u8],
        signature: &[u8],
        public_key: &[u8],
        curve: ECCurve,
    ) -> CryptoResult<bool> {
        match curve {
            #[cfg(feature = "extra-curves")]
            ECCurve::Secp256k1 => {
                if signature.len() != 64 {
                    return Err(CryptoError::invalid_argument(
                        "Invalid signature or public key length",
                    ));
                }
                let sig_bytes: [u8; 64] = signature
                    .try_into()
                    .map_err(|_| CryptoError::invalid_signature("Invalid signature length"))?;
                verify_ecdsa_raw64_with_hash(
                    data,
                    &sig_bytes,
                    public_key,
                    ECCurve::Secp256k1,
                    HashAlgorithm::Sha256,
                )
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Secp256k1 => Err(CryptoError::invalid_argument(
                "secp256k1 support requires extra-curves feature",
            )),
            ECCurve::Secp256r1 => {
                if signature.len() != 64 {
                    return Err(CryptoError::invalid_signature("Invalid signature length"));
                }
                let sig_bytes: [u8; 64] = signature
                    .try_into()
                    .map_err(|_| CryptoError::invalid_signature("Invalid signature length"))?;
                verify_ecdsa_raw64_with_hash(
                    data,
                    &sig_bytes,
                    public_key,
                    ECCurve::Secp256r1,
                    HashAlgorithm::Sha256,
                )
            }
            #[cfg(feature = "extra-curves")]
            ECCurve::Ed25519 => {
                if signature.len() != 64 || public_key.len() != 32 {
                    return Err(CryptoError::invalid_argument(
                        "Invalid signature or public key length",
                    ));
                }
                let sig_bytes: [u8; 64] = signature
                    .try_into()
                    .map_err(|_| CryptoError::invalid_signature("Invalid signature length"))?;
                let pub_bytes: [u8; 32] = public_key
                    .try_into()
                    .map_err(|_| CryptoError::invalid_key("Invalid public key length"))?;
                Ed25519Crypto::verify(data, &sig_bytes, &pub_bytes)
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Ed25519 => Err(CryptoError::invalid_argument(
                "Ed25519 support requires extra-curves feature",
            )),
        }
    }
}

/// ECC operations wrapper.
#[derive(Debug, Clone, Copy)]
pub struct ECC;

impl ECC {
    /// Generates a public key from private key.
    pub fn generate_public_key(private_key: &[u8; 32], curve: ECCurve) -> CryptoResult<ECPoint> {
        match curve {
            #[cfg(feature = "extra-curves")]
            ECCurve::Secp256k1 => {
                let pub_bytes = Secp256k1Crypto::derive_public_key(private_key)?;
                ECPoint::from_bytes_with_curve(curve, &pub_bytes)
                    .map_err(|e| CryptoError::invalid_point(e.to_string()))
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Secp256k1 => Err(CryptoError::invalid_argument(
                "secp256k1 support requires extra-curves feature",
            )),
            ECCurve::Secp256r1 => {
                let pub_bytes = Secp256r1Crypto::derive_public_key(private_key)?;
                ECPoint::from_bytes_with_curve(curve, &pub_bytes)
                    .map_err(|e| CryptoError::invalid_point(e.to_string()))
            }
            #[cfg(feature = "extra-curves")]
            ECCurve::Ed25519 => {
                let pub_bytes = Ed25519Crypto::derive_public_key(private_key)?;
                ECPoint::from_bytes_with_curve(curve, &pub_bytes)
                    .map_err(|e| CryptoError::invalid_point(e.to_string()))
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Ed25519 => Err(CryptoError::invalid_argument(
                "Ed25519 support requires extra-curves feature",
            )),
        }
    }

    /// Compresses a public key.
    pub fn compress_public_key(public_key: &ECPoint) -> CryptoResult<Vec<u8>> {
        public_key
            .encode_compressed()
            .map_err(|e| CryptoError::invalid_point(e.to_string()))
    }
}
