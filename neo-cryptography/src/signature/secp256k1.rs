use crate::ecc::is_supported_sec1_point;
use crate::error::CryptoError;
use crate::{Crypto, CryptoResult};
use k256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
use k256::ecdsa::{
    Signature as K256Signature, SigningKey as K256SigningKey, VerifyingKey as K256VerifyingKey,
};
use k256::elliptic_curve::ops::{LinearCombination, Reduce};
use k256::elliptic_curve::{
    CurveAffine, sec1::FromSec1Point as K256FromSec1Point, sec1::ToSec1Point as _,
};
use k256::{
    AffinePoint as K256AffinePoint, ProjectivePoint as K256ProjectivePoint, Scalar as K256Scalar,
    U256 as K256U256,
};
use rand::{RngCore, rngs::OsRng};
use zeroize::Zeroizing;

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

/// Adds two 256-bit big-endian unsigned integers, returning `None` on overflow.
#[inline]
fn add_be256_checked(a: &[u8; 32], b: &[u8; 32]) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    let mut carry = 0u16;
    let mut i = 32;
    while i > 0 {
        i -= 1;
        let sum = u16::from(a[i]) + u16::from(b[i]) + carry;
        out[i] = sum as u8;
        carry = sum >> 8;
    }
    if carry == 0 { Some(out) } else { None }
}

/// Parses the `(r, s, recId)` components exactly like the C# `Crypto
/// ECRecoverInternal`: 65-byte `r[32] || s[32] || v[1]` (v normalized from the
/// Ethereum 27..30 style) or 64-byte `r[32] || yParityAndS[32]` compact format
/// with the parity fused into the top bit of s.
#[inline]
fn parse_ec_recover_components(signature: &[u8]) -> CryptoResult<([u8; 32], [u8; 32], u8)> {
    if signature.len() != 65 && signature.len() != 64 {
        return Err(CryptoError::invalid_signature(
            "Signature must be 65 or 64 bytes",
        ));
    }

    let mut r = [0u8; 32];
    r.copy_from_slice(&signature[..32]);
    let mut s = [0u8; 32];
    s.copy_from_slice(&signature[32..64]);

    if signature.len() == 65 {
        // v could be 0..3 or 27..30 (Ethereum style).
        let v = signature[64];
        let rec_id = if v >= 27 { v - 27 } else { v };
        if rec_id > 3 {
            return Err(CryptoError::invalid_signature(
                "Recovery value must be in range [0..3] after normalization",
            ));
        }
        Ok((r, s, rec_id))
    } else {
        // Mask out the top bit to get s; the bit itself is the yParity.
        let rec_id = u8::from(s[0] & 0x80 != 0);
        s[0] &= 0x7F;
        Ok((r, s, rec_id))
    }
}

/// Rejects zero and order-size R/S values (the C# `checkRS` gate of
/// `Crypto.ECRecover`, active since Huyao).
#[inline]
fn check_rs(r: &[u8; 32], s: &[u8; 32]) -> CryptoResult<()> {
    const ZERO: [u8; 32] = [0u8; 32];
    if *r == ZERO || *s == ZERO || *r >= SECP256K1_ORDER || *s >= SECP256K1_ORDER {
        return Err(CryptoError::invalid_signature("Invalid R or S value"));
    }
    Ok(())
}

fn recover_public_key_inner(
    message_hash: &[u8],
    r_bytes: [u8; 32],
    s_bytes: [u8; 32],
    rec_id: u8,
) -> CryptoResult<Vec<u8>> {
    let msg_hash: [u8; 32] = message_hash
        .try_into()
        .map_err(|_| CryptoError::invalid_argument("Message hash must be 32 bytes"))?;

    // Decompose recId into i = recId >> 1 (0 or 1) and yBit = recId & 1.
    let i_part = rec_id >> 1;
    let y_bit = rec_id & 1 == 1;

    // Reduce r, s, e modulo the prime group order N using fixed-size stack
    // field arithmetic (identical to BouncyCastle's BigInteger modular ops,
    // including pre-Huyao v0 wrapping for r/s >= N and s == 0).
    let r_scalar = <K256Scalar as Reduce<K256U256>>::reduce(&K256U256::from_be_slice(&r_bytes));
    let Some(r_inv) = Option::<K256Scalar>::from(r_scalar.invert()) else {
        return Err(CryptoError::invalid_signature(
            "R is not invertible modulo the group order",
        ));
    };
    let s_scalar = <K256Scalar as Reduce<K256U256>>::reduce(&K256U256::from_be_slice(&s_bytes));
    let e_scalar = <K256Scalar as Reduce<K256U256>>::reduce(&K256U256::from_be_slice(&msg_hash));
    let e_inv = -e_scalar;
    let sr_inv = r_inv * s_scalar;
    let e_invr_inv = r_inv * e_inv;

    // x = r + iPart * n, bounded by the field prime P like the C# check.
    let x_bytes = if i_part == 0 {
        r_bytes
    } else {
        add_be256_checked(&r_bytes, &SECP256K1_ORDER).ok_or_else(|| {
            CryptoError::invalid_signature("X coordinate is out of range for secp256k1 curve")
        })?
    };
    if x_bytes >= SECP256K1_PRIME {
        return Err(CryptoError::invalid_signature(
            "X coordinate is out of range for secp256k1 curve",
        ));
    }

    // Decompress R through SEC1 compressed decoding — mirrors the C#
    // `DecompressKey`/BouncyCastle `DecodePoint` call.
    let mut compressed = [0u8; 33];
    compressed[0] = if y_bit { 0x03 } else { 0x02 };
    compressed[1..].copy_from_slice(&x_bytes);
    let encoded = K256Sec1Point::from_bytes(compressed)
        .map_err(|_| CryptoError::invalid_signature("Invalid R point encoding"))?;
    let r_affine = K256AffinePoint::from_sec1_point(&encoded)
        .into_option()
        .ok_or_else(|| {
            CryptoError::invalid_signature("R point is not valid on the secp256k1 curve")
        })?;

    // Q = eInvrInv * G + srInv * R using Shamir's simultaneous linear combination.
    let q = K256ProjectivePoint::lincomb(&[
        (K256ProjectivePoint::GENERATOR, e_invr_inv),
        (K256ProjectivePoint::from(r_affine), sr_inv),
    ]);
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
    let sig = K256Signature::from_slice(signature)
        .map_err(|e| CryptoError::invalid_signature(format!("Invalid signature: {e}")))?;
    // Neo N3 / C# BouncyCastle accepts non-malleable and high-S signatures alike;
    // k256 enforces low-S unless normalized first.
    let sig = sig.normalize_s();
    let pubkey = K256VerifyingKey::from_sec1_bytes(public_key)
        .map_err(|e| CryptoError::invalid_key(format!("Invalid public key: {e}")))?;
    Ok(pubkey.verify_prehash(digest, &sig).is_ok())
}

impl Secp256k1Crypto {
    /// Generates a new random private key.
    ///
    /// # Errors
    /// Returns an error if a valid key cannot be generated after `MAX_KEY_GEN_ATTEMPTS` attempts.
    /// This should only occur if the system RNG is misbehaving.
    pub fn generate_private_key() -> CryptoResult<Zeroizing<[u8; 32]>> {
        let mut rng = OsRng;
        for _ in 0..MAX_KEY_GEN_ATTEMPTS {
            let mut candidate = Zeroizing::new([0u8; 32]);
            rng.fill_bytes(candidate.as_mut());
            if let Ok(secret_key) = K256SigningKey::from_slice(candidate.as_ref()) {
                return Ok(Zeroizing::new(secret_key.to_bytes().into()));
            }
        }
        Err(CryptoError::key_generation_failed(format!(
            "Failed to generate valid secp256k1 private key after {MAX_KEY_GEN_ATTEMPTS} attempts"
        )))
    }

    /// Derives public key from private key.
    pub fn derive_public_key(private_key: &[u8; 32]) -> CryptoResult<[u8; 33]> {
        let secret_key = K256SigningKey::from_slice(private_key)
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;
        let compressed = secret_key.verifying_key().to_sec1_point(true);
        let mut out = [0u8; 33];
        out.copy_from_slice(compressed.as_bytes());
        Ok(out)
    }

    /// Signs a message with secp256k1.
    pub fn sign(message: &[u8], private_key: &[u8; 32]) -> CryptoResult<[u8; 64]> {
        let secret_key = K256SigningKey::from_slice(private_key)
            .map_err(|e| CryptoError::invalid_key(format!("Invalid private key: {e}")))?;

        let message_hash = Crypto::sha256(message);
        let signature: K256Signature = secret_key
            .sign_prehash(&message_hash)
            .map_err(|e| CryptoError::invalid_argument(format!("Failed to sign message: {e}")))?;
        let signature = signature.normalize_s();
        Ok(signature.to_bytes().into())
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
        recover_public_key_inner(message_hash, r, s, rec_id)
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
        recover_public_key_inner(message_hash, r, s, rec_id)
    }
}
