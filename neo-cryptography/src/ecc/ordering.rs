use super::curve::ECCurve;
#[cfg(feature = "extra-curves")]
use super::point::is_supported_sec1_point;
use super::point::ECPoint;
use crate::error::{CryptoError, CryptoResult};
use crate::signature::Secp256r1Crypto;
#[cfg(feature = "extra-curves")]
use ed25519_dalek::SigningKey as Ed25519SigningKey;
#[cfg(feature = "extra-curves")]
use k256::ecdsa::{
    Signature as K256Signature, SigningKey as K256SigningKey, VerifyingKey as K256VerifyingKey,
};
#[cfg(feature = "extra-curves")]
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature as P256Signature, SigningKey as P256SigningKey};
use p256::elliptic_curve::{Generate, sec1::ToSec1Point};
#[cfg(feature = "extra-curves")]
use rand::{RngCore, rngs::OsRng};
use std::cmp::Ordering;
use zeroize::Zeroizing;

impl PartialOrd for ECPoint {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// Ordering mirrors the C# `Neo.Cryptography.ECC.ECPoint.CompareTo` implementation:
// - Points must be on the same curve to be comparable in C# (it throws otherwise).
// - Infinity compares before finite points.
// - Finite points compare by X coordinate, then Y coordinate (numeric compare).
//
// For robustness/determinism in Rust, we define an order across curves by comparing
// the curve first, then applying the C# ordering within the curve.
//
// Both short-Weierstrass curves are stored compressed (`0x02|0x03 || X`). That
// form settles every comparison with distinct X (big-endian bytes) and every
// comparison of a point with itself, without a scalar decomposition. Equal X
// with different tags is the pair (x, y) and (x, p - y): the compressed form
// carries only the parity of Y, not its magnitude, so that case returns `None`
// and the decompressing path decides. Sorting validators and candidates does
// thousands of these comparisons per block and the equal-X pair almost never
// occurs.
pub(super) fn compare_compressed_short_weierstrass(left: &[u8], right: &[u8]) -> Option<Ordering> {
    if left.len() != 33 || right.len() != 33 {
        return None;
    }
    let (left_tag, left_x) = left.split_first()?;
    let (right_tag, right_x) = right.split_first()?;
    if !matches!((*left_tag, *right_tag), (0x02..=0x03, 0x02..=0x03)) {
        return None;
    }
    match left_x.cmp(right_x) {
        Ordering::Equal if left_tag == right_tag => Some(Ordering::Equal),
        Ordering::Equal => None,
        ordering => Some(ordering),
    }
}

impl Ord for ECPoint {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.curve.cmp(&other.curve) {
            Ordering::Equal => {}
            non_equal => return non_equal,
        }

        match (self.is_infinity(), other.is_infinity()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            (false, false) => {}
        }

        match self.curve {
            ECCurve::Secp256r1 => {
                if let Some(ordering) =
                    compare_compressed_short_weierstrass(&self.data, &other.data)
                {
                    return ordering;
                }
                match (
                    Self::parse_p256_point(&self.data),
                    Self::parse_p256_point(&other.data),
                ) {
                    (Ok(left), Ok(right)) => left
                        .to_sec1_point(false)
                        .as_bytes()
                        .cmp(right.to_sec1_point(false).as_bytes()),
                    _ => self.data.cmp(&other.data),
                }
            }
            ECCurve::Secp256k1 => {
                if let Some(ordering) =
                    compare_compressed_short_weierstrass(&self.data, &other.data)
                {
                    return ordering;
                }
                #[cfg(feature = "extra-curves")]
                {
                    match (
                        Self::parse_k256_point(&self.data),
                        Self::parse_k256_point(&other.data),
                    ) {
                        (Ok(left), Ok(right)) => left
                            .to_sec1_point(false)
                            .as_bytes()
                            .cmp(right.to_sec1_point(false).as_bytes()),
                        _ => self.data.cmp(&other.data),
                    }
                }
                #[cfg(not(feature = "extra-curves"))]
                {
                    self.data.cmp(&other.data)
                }
            }
            // Ed25519 isn't used by Neo N3 consensus/committee keys, but keep a deterministic order.
            ECCurve::Ed25519 => self.data.cmp(&other.data),
        }
    }
}

/// Verifies a signature for the specified curve.
///
/// For secp256r1/secp256k1 the message is hashed internally using SHA-256 by the
/// ECDSA implementation. For Ed25519, the message is verified directly.
pub fn verify_signature(
    curve: ECCurve,
    public_key: &[u8],
    message: &[u8],
    signature: &[u8],
) -> CryptoResult<bool> {
    match curve {
        ECCurve::Secp256r1 => verify_signature_secp256r1(public_key, message, signature),
        #[cfg(feature = "extra-curves")]
        ECCurve::Secp256k1 => verify_signature_secp256k1(public_key, message, signature),
        #[cfg(not(feature = "extra-curves"))]
        ECCurve::Secp256k1 => Err(CryptoError::invalid_argument(
            "secp256k1 support requires extra-curves feature",
        )),
        #[cfg(feature = "extra-curves")]
        ECCurve::Ed25519 => verify_ed25519(public_key, message, signature),
        #[cfg(not(feature = "extra-curves"))]
        ECCurve::Ed25519 => Err(CryptoError::invalid_argument(
            "Ed25519 support requires extra-curves feature",
        )),
    }
}

/// Verifies a secp256r1 (P-256) signature.
///
/// Supports both raw 64-byte `r || s` signatures and ASN.1 DER signatures,
/// delegating verification to `ring` via [`Secp256r1Crypto`].
pub fn verify_signature_secp256r1(
    public_key: &[u8],
    message: &[u8],
    signature: &[u8],
) -> CryptoResult<bool> {
    let uncompressed = Secp256r1Crypto::decompress_uncompressed(public_key)?;

    if signature.len() == 64 {
        let mut raw_sig = [0u8; 64];
        raw_sig.copy_from_slice(signature);
        return Secp256r1Crypto::verify_uncompressed(message, &raw_sig, &uncompressed);
    }

    let sig = P256Signature::from_der(signature)
        .map_err(|e| CryptoError::invalid_signature(format!("Invalid secp256r1 signature: {e}")))?;
    let raw_sig: [u8; 64] = sig.to_bytes().into();
    Secp256r1Crypto::verify_uncompressed(message, &raw_sig, &uncompressed)
}

/// Verifies a secp256k1 signature.
#[cfg(feature = "extra-curves")]
pub fn verify_signature_secp256k1(
    public_key: &[u8],
    message: &[u8],
    signature: &[u8],
) -> CryptoResult<bool> {
    if !is_supported_sec1_point(public_key) {
        return Err(CryptoError::invalid_key(
            "Invalid secp256k1 public key: unsupported SEC1 encoding",
        ));
    }
    let verifying_key = K256VerifyingKey::from_sec1_bytes(public_key)
        .map_err(|e| CryptoError::invalid_key(format!("Invalid secp256k1 public key: {e}")))?;

    let sig = if signature.len() == 64 {
        K256Signature::from_slice(signature)
    } else {
        K256Signature::from_der(signature)
    }
    .map_err(|e| CryptoError::invalid_signature(format!("Invalid secp256k1 signature: {e}")))?;
    let sig = sig.normalize_s();

    Ok(verifying_key.verify(message, &sig).is_ok())
}

/// Verifies an Ed25519 signature.
#[cfg(feature = "extra-curves")]
pub fn verify_ed25519(public_key: &[u8], message: &[u8], signature: &[u8]) -> CryptoResult<bool> {
    let pk_bytes: [u8; 32] = public_key
        .try_into()
        .map_err(|_| CryptoError::invalid_key("Ed25519 public key must be 32 bytes"))?;
    let sig_bytes: [u8; 64] = signature
        .try_into()
        .map_err(|_| CryptoError::invalid_signature("Ed25519 signature must be 64 bytes"))?;
    crate::signature::Ed25519Crypto::verify(message, &sig_bytes, &pk_bytes)
}

/// Generates a random keypair for the specified curve.
///
/// The private key is returned wrapped in [`Zeroizing`] so it is automatically
/// zeroed when dropped, preventing secret material from lingering in memory.
pub fn generate_keypair(curve: ECCurve) -> CryptoResult<(Zeroizing<Vec<u8>>, ECPoint)> {
    match curve {
        ECCurve::Secp256r1 => {
            let signing_key = P256SigningKey::generate();
            let verifying_key = signing_key.verifying_key();
            let private_key = Zeroizing::new(signing_key.to_bytes().to_vec());
            let public_point = ECPoint::new_unchecked(
                curve,
                verifying_key.to_sec1_point(true).as_bytes().to_vec(),
            )?;
            Ok((private_key, public_point))
        }
        #[cfg(feature = "extra-curves")]
        ECCurve::Secp256k1 => {
            let signing_key = K256SigningKey::generate();
            let verifying_key = signing_key.verifying_key();
            let private_key = Zeroizing::new(signing_key.to_bytes().to_vec());
            let public_point = ECPoint::new_unchecked(
                curve,
                verifying_key.to_sec1_point(true).as_bytes().to_vec(),
            )?;
            Ok((private_key, public_point))
        }
        #[cfg(not(feature = "extra-curves"))]
        ECCurve::Secp256k1 => Err(CryptoError::invalid_argument(
            "secp256k1 support requires extra-curves feature",
        )),
        #[cfg(feature = "extra-curves")]
        ECCurve::Ed25519 => {
            // ed25519-dalek 3 takes its randomness from `rand_core` 0.10, which
            // this workspace does not link; a seed is any 32 random bytes.
            let mut seed = Zeroizing::new([0u8; 32]);
            OsRng.fill_bytes(&mut *seed);
            let signing_key = Ed25519SigningKey::from_bytes(&seed);
            let private_key = Zeroizing::new(signing_key.to_bytes().to_vec());
            let public_point =
                ECPoint::new_unchecked(curve, signing_key.verifying_key().to_bytes().to_vec())?;
            Ok((private_key, public_point))
        }
        #[cfg(not(feature = "extra-curves"))]
        ECCurve::Ed25519 => Err(CryptoError::invalid_argument(
            "Ed25519 support requires extra-curves feature",
        )),
    }
}
