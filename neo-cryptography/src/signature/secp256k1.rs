use crate::ecc::is_supported_sec1_point;
use crate::error::CryptoError;
use crate::{Crypto, CryptoResult};
use k256::elliptic_curve::PrimeField as K256PrimeField;
use k256::elliptic_curve::{
    CurveAffine, sec1::FromSec1Point as K256FromSec1Point, sec1::ToSec1Point as _,
};
use k256::{
    AffinePoint as K256AffinePoint, ProjectivePoint as K256ProjectivePoint, Scalar as K256Scalar,
};
use num_bigint::{BigInt, Sign};
use num_traits::{One, Zero};
use rand::{RngCore, rngs::OsRng};
use secp256k1::{
    All as Secp256k1All, Message, PublicKey as Secp256k1PublicKey, Secp256k1,
    SecretKey as Secp256k1SecretKey,
    ecdsa::{RecoverableSignature, RecoveryId},
};
use zeroize::Zeroizing;

static SECP256K1_CTX: std::sync::OnceLock<Secp256k1<Secp256k1All>> = std::sync::OnceLock::new();

#[inline]
pub(super) fn secp256k1_context() -> &'static Secp256k1<Secp256k1All> {
    SECP256K1_CTX.get_or_init(Secp256k1::new)
}

/// SEC1 encoding of a secp256k1 point.
type K256Sec1Point = k256::elliptic_curve::sec1::Sec1Point<k256::Secp256k1>;

/// ECDSA operations for secp256k1 (Bitcoin's curve).
#[derive(Debug, Clone, Copy)]
pub struct Secp256k1Crypto;

/// Maximum attempts for key generation to prevent infinite loops in case of RNG failure.
const MAX_KEY_GEN_ATTEMPTS: usize = 1000;

/// secp256k1 group order N (the C# `ECCurve.Secp256k1.BouncyCastleCurve.N` constant).
pub(super) const SECP256K1_ORDER: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE,
    0xBA, 0xAE, 0xDC, 0xE6, 0xAF, 0x48, 0xA0, 0x3B, 0xBF, 0xD2, 0x5E, 0x8C, 0xD0, 0x36, 0x41, 0x41,
];

/// secp256k1 field prime P.
const SECP256K1_PRIME: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFC, 0x2F,
];

/// `(a mod m)` with a non-negative result, like BouncyCastle `BigInteger.Mod`.
fn mod_floor(value: &BigInt, modulus: &BigInt) -> BigInt {
    let rem = value % modulus;
    if rem.sign() == Sign::Minus {
        rem + modulus
    } else {
        rem
    }
}

/// Extended-Euclidean modular inverse; `None` when `value` and `modulus` are
/// not coprime (mirrors BouncyCastle `BigInteger.ModInverse`, which throws).
fn mod_inverse(value: &BigInt, modulus: &BigInt) -> Option<BigInt> {
    let (mut t, mut new_t) = (BigInt::zero(), BigInt::one());
    let (mut r, mut new_r) = (modulus.clone(), mod_floor(value, modulus));
    while new_r.sign() != Sign::NoSign {
        let quotient = &r / &new_r;
        let next_t = &t - &quotient * &new_t;
        t = std::mem::replace(&mut new_t, next_t);
        let next_r = &r - &quotient * &new_r;
        r = std::mem::replace(&mut new_r, next_r);
    }
    if r == BigInt::one() {
        Some(mod_floor(&t, modulus))
    } else {
        None
    }
}

/// Big-endian 32-byte encoding of a non-negative integer.
fn to_32_bytes_be(value: &BigInt) -> [u8; 32] {
    let bytes = value.to_bytes_be().1;
    let mut out = [0u8; 32];
    out[32 - bytes.len()..].copy_from_slice(&bytes);
    out
}

/// Parses the `(r, s, recId)` components exactly like the C# `Crypto
/// ECRecoverInternal`: 65-byte `r[32] || s[32] || v[1]` (v normalized from the
/// Ethereum 27..30 style) or 64-byte `r[32] || yParityAndS[32]` compact format
/// with the parity fused into the top bit of s.
fn parse_ec_recover_components(signature: &[u8]) -> CryptoResult<(BigInt, BigInt, u8)> {
    if signature.len() != 65 && signature.len() != 64 {
        return Err(CryptoError::invalid_signature(
            "Signature must be 65 or 64 bytes",
        ));
    }

    let r = BigInt::from_bytes_be(Sign::Plus, &signature[..32]);
    if signature.len() == 65 {
        // v could be 0..3 or 27..30 (Ethereum style).
        let v = signature[64];
        let rec_id = if v >= 27 { v - 27 } else { v };
        if rec_id > 3 {
            return Err(CryptoError::invalid_signature(
                "Recovery value must be in range [0..3] after normalization",
            ));
        }
        let s = BigInt::from_bytes_be(Sign::Plus, &signature[32..64]);
        Ok((r, s, rec_id))
    } else {
        // Mask out the top bit to get s; the bit itself is the yParity.
        let y_parity_and_s = BigInt::from_bytes_be(Sign::Plus, &signature[32..]);
        let mask = (BigInt::one() << 255u32) - 1u32;
        let s = &y_parity_and_s & &mask;
        let rec_id = u8::from(signature[32] & 0x80 != 0);
        Ok((r, s, rec_id))
    }
}

/// Rejects zero and order-size R/S values (the C# `checkRS` gate of
/// `Crypto.ECRecover`, active since Huyao).
fn check_rs(r: &BigInt, s: &BigInt) -> CryptoResult<()> {
    let order = BigInt::from_bytes_be(Sign::Plus, &SECP256K1_ORDER);
    if r.sign() == Sign::NoSign || s.sign() == Sign::NoSign || *r >= order || *s >= order {
        return Err(CryptoError::invalid_signature("Invalid R or S value"));
    }
    Ok(())
}

pub(super) fn verify_secp256k1_digest(
    digest: &[u8; 32],
    signature: &[u8; 64],
    public_key: &[u8],
) -> CryptoResult<bool> {
    // C# `ECPoint.DecodePoint` only accepts compressed (0x02/0x03) and
    // uncompressed (0x04) SEC1 encodings; reject hybrid (0x06/0x07) and compact (0x05).
    if !is_supported_sec1_point(public_key) {
        return Err(CryptoError::invalid_key(
            "Invalid public key: unsupported secp256k1 SEC1 encoding",
        ));
    }
    let mut sig = secp256k1::ecdsa::Signature::from_compact(signature)
        .map_err(|e| CryptoError::invalid_signature(format!("Invalid signature: {e}")))?;
    // Neo N3 / C# BouncyCastle accepts non-malleable and high-S signatures alike;
    // libsecp256k1 enforces low-S unless normalized first.
    sig.normalize_s();
    let pubkey = Secp256k1PublicKey::from_slice(public_key)
        .map_err(|e| CryptoError::invalid_key(format!("Invalid public key: {e}")))?;
    let msg = Message::from_digest_slice(digest)
        .map_err(|e| CryptoError::invalid_argument(format!("Invalid message: {e}")))?;
    Ok(secp256k1_context()
        .verify_ecdsa(&msg, &sig, &pubkey)
        .is_ok())
}

impl Secp256k1Crypto {
    /// Generates a new random private key.
    ///
    /// # Errors
    /// Returns an error if a valid key cannot be generated after `MAX_KEY_GEN_ATTEMPTS` attempts.
    /// This should only occur if the system RNG is misbehaving.
    pub fn generate_private_key() -> CryptoResult<[u8; 32]> {
        let mut rng = OsRng;
        for _ in 0..MAX_KEY_GEN_ATTEMPTS {
            let mut candidate = Zeroizing::new([0u8; 32]);
            rng.fill_bytes(candidate.as_mut());
            if let Ok(secret_key) = Secp256k1SecretKey::from_slice(candidate.as_ref()) {
                return Ok(secret_key.secret_bytes());
            }
        }
        Err(CryptoError::key_generation_failed(format!(
            "Failed to generate valid secp256k1 private key after {MAX_KEY_GEN_ATTEMPTS} attempts"
        )))
    }

    /// Derives public key from private key.
    pub fn derive_public_key(private_key: &[u8; 32]) -> CryptoResult<[u8; 33]> {
        let secp = secp256k1_context();
        let secret_key = Secp256k1SecretKey::from_slice(private_key)
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        let public_key = Secp256k1PublicKey::from_secret_key(secp, &secret_key);
        Ok(public_key.serialize())
    }

    /// Signs a message with secp256k1.
    pub fn sign(message: &[u8], private_key: &[u8; 32]) -> CryptoResult<[u8; 64]> {
        let secp = secp256k1_context();
        let secret_key = Secp256k1SecretKey::from_slice(private_key)
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;

        let message_hash = Crypto::sha256(message);
        let message = Message::from_digest_slice(&message_hash)
            .map_err(|e| CryptoError::invalid_argument(format!("Invalid message: {e}")))?;

        let mut signature = secp.sign_ecdsa(&message, &secret_key);
        signature.normalize_s();
        Ok(signature.serialize_compact())
    }

    /// Verifies a secp256k1 signature.
    pub fn verify(
        message: &[u8],
        signature: &[u8; 64],
        public_key: &[u8; 33],
    ) -> CryptoResult<bool> {
        let message_hash = Crypto::sha256(message);
        verify_secp256k1_digest(&message_hash, signature, public_key)
    }

    /// Recovers a compressed secp256k1 public key from a message hash and signature.
    ///
    /// Accepts 65-byte (r||s||v) or 64-byte EIP-2098 compact signatures.
    ///
    /// This matches C# v3.11.2 `Crypto.ECRecover` (the Huyao
    /// `recoverSecp256K1`): zero and order-size R/S values are rejected before
    /// the recovery runs. The pre-Huyao compatibility behaviour lives in
    /// [`Secp256k1Crypto::recover_public_key_v0`].
    pub fn recover_public_key(message_hash: &[u8], signature: &[u8]) -> CryptoResult<Vec<u8>> {
        if message_hash.len() != 32 {
            return Err(CryptoError::invalid_argument(
                "Message hash must be 32 bytes",
            ));
        }

        let (r, s, rec_id) = parse_ec_recover_components(signature)?;
        check_rs(&r, &s)?;

        let msg = Message::from_digest_slice(message_hash)
            .map_err(|e| CryptoError::invalid_argument(format!("Invalid message hash: {e}")))?;

        let mut sig_bytes = [0u8; 64];
        sig_bytes[..32].copy_from_slice(&to_32_bytes_be(&r));
        sig_bytes[32..].copy_from_slice(&to_32_bytes_be(&s));

        let rec_id = RecoveryId::from_i32(i32::from(rec_id))
            .map_err(|e| CryptoError::invalid_signature(format!("Invalid recovery id: {e}")))?;
        let recoverable = RecoverableSignature::from_compact(&sig_bytes, rec_id).map_err(|e| {
            CryptoError::invalid_signature(format!("Invalid recoverable signature: {e}"))
        })?;

        let secp = secp256k1_context();
        let public_key = secp
            .recover_ecdsa(&msg, &recoverable)
            .map_err(|e| CryptoError::invalid_key(format!("Failed to recover public key: {e}")))?;

        Ok(public_key.serialize().to_vec())
    }

    /// Recovers a compressed secp256k1 public key with the pre-Huyao
    /// compatibility behaviour (C# `Crypto.ECRecoverV0`, the BouncyCastle
    /// recovery that Neo exposes as `recoverSecp256K1` between Echidna and
    /// Huyao).
    ///
    /// R and S are NOT validated against the curve order: the BouncyCastle
    /// modular arithmetic wraps order-size components and treats a zero S as a
    /// zero scalar, so those inputs still produce a key here. The final
    /// compressed encoding mirrors the C# `point.EncodePoint(true)` result.
    pub fn recover_public_key_v0(message_hash: &[u8], signature: &[u8]) -> CryptoResult<Vec<u8>> {
        if message_hash.len() != 32 {
            return Err(CryptoError::invalid_argument(
                "Message hash must be 32 bytes",
            ));
        }

        let (r, s, rec_id) = parse_ec_recover_components(signature)?;

        let order = BigInt::from_bytes_be(Sign::Plus, &SECP256K1_ORDER);
        let prime = BigInt::from_bytes_be(Sign::Plus, &SECP256K1_PRIME);

        // Decompose recId into i = recId >> 1 and yBit = recId & 1.
        let i_part = u32::from(rec_id >> 1);
        let y_bit = rec_id & 1 == 1;

        let e = BigInt::from_bytes_be(Sign::Plus, message_hash);

        // eInv = -e mod n, rInv = (r^-1) mod n, srInv = (s * r^-1) mod n and
        // eInvrInv = (eInv * r^-1) mod n (C# ECRecoverInternal).
        let e_inv = mod_floor(&(-e), &order);
        let Some(r_inv) = mod_inverse(&r, &order) else {
            return Err(CryptoError::invalid_signature(
                "R is not invertible modulo the group order",
            ));
        };
        let sr_inv = mod_floor(&(&r_inv * &s), &order);
        let e_invr_inv = mod_floor(&(&r_inv * &e_inv), &order);

        // x = r + iPart * n, bounded by the field prime like the C# check.
        let x = &r + BigInt::from(i_part) * &order;
        if x >= prime {
            return Err(CryptoError::invalid_signature(
                "X coordinate is out of range for secp256k1 curve",
            ));
        }

        // Decompress R through SEC1 compressed decoding — mirrors the C#
        // `DecompressKey`/BouncyCastle `DecodePoint` call, failing when the
        // parity bit does not produce a curve point. The C# `R * n = infinity`
        // re-check is implied by the on-curve construction here.
        let mut compressed = [0u8; 33];
        compressed[0] = if y_bit { 0x03 } else { 0x02 };
        compressed[1..].copy_from_slice(&to_32_bytes_be(&x));
        let encoded = K256Sec1Point::from_bytes(compressed)
            .map_err(|_| CryptoError::invalid_signature("Invalid R point encoding"))?;
        let r_affine = K256AffinePoint::from_sec1_point(&encoded)
            .into_option()
            .ok_or_else(|| {
                CryptoError::invalid_signature("R point is not valid on the secp256k1 curve")
            })?;

        // Q = eInvrInv * G + srInv * R (C# SumOfTwoMultiplies).
        let e_invr_inv_scalar = K256Scalar::from_repr(to_32_bytes_be(&e_invr_inv).into());
        let sr_inv_scalar = K256Scalar::from_repr(to_32_bytes_be(&sr_inv).into());
        let (Some(e_invr_inv_scalar), Some(sr_inv_scalar)) = (
            Option::<K256Scalar>::from(e_invr_inv_scalar),
            Option::<K256Scalar>::from(sr_inv_scalar),
        ) else {
            return Err(CryptoError::invalid_signature(
                "Recovery scalars exceed the group order",
            ));
        };

        let q = K256ProjectivePoint::mul_by_generator(&e_invr_inv_scalar)
            + K256ProjectivePoint::from(r_affine) * sr_inv_scalar;
        let q_affine = q.to_affine();
        if bool::from(q_affine.is_identity()) {
            // C# cannot encode the point at infinity and surfaces it as an
            // ArgumentException (CryptoLib degrades that to null).
            return Err(CryptoError::invalid_signature(
                "Recovered point is the point at infinity",
            ));
        }

        Ok(q_affine.to_sec1_point(true).as_bytes().to_vec())
    }
}
