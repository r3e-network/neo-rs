use crate::CryptoResult;
use crate::error::CryptoError;
use core::convert::TryFrom;
use curve25519_dalek::{
    edwards::{CompressedEdwardsY, EdwardsPoint},
    scalar::Scalar as Curve25519Scalar,
};
use ed25519_dalek::Signer as _;
use ed25519_dalek::SigningKey as Ed25519SigningKey;
use rand::{RngCore, rngs::OsRng};
use sha2::{Digest as _, Sha512};
use zeroize::Zeroizing;

/// Ed25519 operations.
#[derive(Debug, Clone, Copy)]
pub struct Ed25519Crypto;

impl Ed25519Crypto {
    /// Generates a new random private key using cryptographically secure RNG.
    pub fn generate_private_key() -> Zeroizing<[u8; 32]> {
        // ed25519-dalek 3 takes its randomness from `rand_core` 0.10, which this
        // workspace does not link; a seed is any 32 random bytes.
        let mut seed = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(&mut *seed);
        Zeroizing::new(Ed25519SigningKey::from_bytes(&seed).to_bytes())
    }

    /// Derives public key from private key.
    pub fn derive_public_key(private_key: &[u8; 32]) -> CryptoResult<[u8; 32]> {
        let signing_key = Ed25519SigningKey::try_from(private_key.as_slice())
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        Ok(signing_key.verifying_key().to_bytes())
    }

    /// Signs a message with Ed25519.
    pub fn sign(message: &[u8], private_key: &[u8; 32]) -> CryptoResult<[u8; 64]> {
        let signing_key = Ed25519SigningKey::try_from(private_key.as_slice())
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        let signature = signing_key.sign(message);
        Ok(signature.to_bytes())
    }

    /// Verifies an Ed25519 signature matching C# BouncyCastle `Ed25519Signer`.
    pub fn verify(
        message: &[u8],
        signature: &[u8; 64],
        public_key: &[u8; 32],
    ) -> CryptoResult<bool> {
        // Reject non-canonical encodings (y >= p = 2^255 - 19) to match
        // BouncyCastle `Ed25519.ValidatePublicKeyPartial`.
        if is_non_canonical_edwards_y(public_key) {
            return Err(CryptoError::invalid_key(
                "Invalid public key: non-canonical Ed25519 encoding",
            ));
        }

        let point_a = CompressedEdwardsY(*public_key)
            .decompress()
            .ok_or_else(|| CryptoError::invalid_key("Invalid public key: invalid Ed25519 point"))?;
        if point_a.compress().as_bytes() != public_key {
            return Err(CryptoError::invalid_key(
                "Invalid public key: non-canonical Ed25519 encoding",
            ));
        }
        if point_a.is_small_order() {
            return Err(CryptoError::invalid_key(
                "Invalid public key: small-order Ed25519 point",
            ));
        }

        let r_bytes: [u8; 32] = signature[..32]
            .try_into()
            .map_err(|_| CryptoError::invalid_signature("Invalid signature"))?;
        let s_bytes: [u8; 32] = signature[32..]
            .try_into()
            .map_err(|_| CryptoError::invalid_signature("Invalid signature"))?;

        // BouncyCastle rejects non-canonical R (y >= p or x == 0 && sign == 1),
        // non-curve R, and S >= L by returning false rather than throwing.
        if is_non_canonical_edwards_y(&r_bytes) {
            return Ok(false);
        }
        let Some(s) =
            Option::<Curve25519Scalar>::from(Curve25519Scalar::from_canonical_bytes(s_bytes))
        else {
            return Ok(false);
        };
        let Some(point_r) = CompressedEdwardsY(r_bytes).decompress() else {
            return Ok(false);
        };
        if point_r.compress().as_bytes() != &r_bytes {
            return Ok(false);
        }

        let mut hasher = Sha512::new();
        hasher.update(r_bytes);
        hasher.update(public_key);
        hasher.update(message);
        let h: [u8; 64] = hasher.finalize().into();
        let k = Curve25519Scalar::from_bytes_mod_order_wide(&h);

        // Cofactored verification matching BouncyCastle `Ed25519Signer`:
        // [8]([S]B - [k]A - R) == 0.
        let diff = EdwardsPoint::vartime_double_scalar_mul_basepoint(&(-k), &point_a, &s) - point_r;
        Ok(diff.is_small_order())
    }
}

#[inline]
fn is_non_canonical_edwards_y(bytes: &[u8; 32]) -> bool {
    (bytes[31] & 0x7f) == 0x7f && bytes[1..31].iter().all(|&b| b == 0xff) && bytes[0] >= 0xed
}
