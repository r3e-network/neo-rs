#![allow(unsafe_code)]
use super::curve::ECCurve;
use super::ordering::verify_signature;
use crate::error::{CryptoError, CryptoResult};
#[cfg(feature = "extra-curves")]
use ed25519_dalek::VerifyingKey;
#[cfg(feature = "extra-curves")]
use k256::{AffinePoint as K256AffinePoint, elliptic_curve::CurveAffine};
use p256::{
    AffinePoint as P256AffinePoint,
    ecdsa::VerifyingKey as P256VerifyingKey,
    elliptic_curve::sec1::{FromSec1Point, ToSec1Point},
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::hash::{Hash, Hasher};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// SEC1 encoding of a secp256r1 point.
type P256Sec1Point = p256::elliptic_curve::sec1::Sec1Point<p256::NistP256>;
/// SEC1 encoding of a secp256k1 point.
#[cfg(feature = "extra-curves")]
type K256Sec1Point = k256::elliptic_curve::sec1::Sec1Point<k256::Secp256k1>;

/// Upper bound on the number of distinct validated secp256r1 public keys kept in
/// [`VALIDATED_P256_POINTS`].
pub(super) const VALIDATED_P256_POINT_CAP: usize = 16_384;

/// Number of cache-line-aligned shards in [`VALIDATED_P256_POINTS`].
const VALIDATED_P256_SHARDS: usize = 64;

/// Maximum number of entries retained per shard.
const VALIDATED_P256_SHARD_CAP: usize = VALIDATED_P256_POINT_CAP / VALIDATED_P256_SHARDS;

fn p256_hash_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher as _};
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    })
}

/// Fast non-cryptographic hasher for validated 33-byte P-256 compressed keys,
/// seeded once per process and mixing every input byte.
pub(super) struct P256KeyHasher(u64);

impl Default for P256KeyHasher {
    #[inline]
    fn default() -> Self {
        Self(p256_hash_seed())
    }
}

impl Hasher for P256KeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut state = self.0;
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            let v = u64::from_ne_bytes(chunk);
            state = (state ^ v)
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .rotate_left(27);
        }
        for &b in remainder {
            state = (state ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
        self.0 = state;
    }
}

#[derive(Clone, Copy)]
pub(super) struct CachedP256Point {
    pub(super) uncompressed: [u8; 65],
    pub(super) verifying_key: P256VerifyingKey,
}

#[repr(align(64))]
struct P256CacheShard(
    parking_lot::RwLock<
        std::collections::HashMap<
            [u8; 33],
            CachedP256Point,
            std::hash::BuildHasherDefault<P256KeyHasher>,
        >,
    >,
);

/// 64-shard cache-line-aligned store of validated P-256 points (uncompressed SEC1 + `VerifyingKey`).
pub(super) struct ValidatedP256Cache {
    shards: [P256CacheShard; VALIDATED_P256_SHARDS],
}

#[cfg(test)]
static TLS_P256_CACHE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const TLS_P256_CACHE_SLOTS: usize = 32;

struct TlsP256Slot {
    occupied: bool,
    #[cfg(test)]
    epoch: u64,
    compressed: [u8; 33],
    entry: core::mem::MaybeUninit<CachedP256Point>,
}

struct TlsP256Cache {
    slots: [TlsP256Slot; TLS_P256_CACHE_SLOTS],
}

impl TlsP256Cache {
    const fn new() -> Self {
        Self {
            slots: [const {
                TlsP256Slot {
                    occupied: false,
                    #[cfg(test)]
                    epoch: 0,
                    compressed: [0u8; 33],
                    entry: core::mem::MaybeUninit::uninit(),
                }
            }; TLS_P256_CACHE_SLOTS],
        }
    }
}

thread_local! {
    static TLS_P256_POINTS: core::cell::UnsafeCell<TlsP256Cache> =
        const { core::cell::UnsafeCell::new(TlsP256Cache::new()) };
}

#[inline]
fn tls_p256_get(compressed: &[u8; 33]) -> Option<CachedP256Point> {
    let idx = (compressed[32] as usize) & (TLS_P256_CACHE_SLOTS - 1);
    #[cfg(test)]
    let cur_epoch = TLS_P256_CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    TLS_P256_POINTS.with(|cell| {
        // SAFETY: `TLS_P256_POINTS` is thread-local and never re-entrantly borrowed
        // inside `tls_p256_get`; `idx < TLS_P256_CACHE_SLOTS` by bitmask; `entry`
        // is initialized whenever `slot.occupied` is `true`.
        unsafe {
            let slot = (*cell.get()).slots.get_unchecked(idx);
            if slot.occupied && slot.compressed == *compressed {
                #[cfg(test)]
                if slot.epoch != cur_epoch {
                    return None;
                }
                return Some(slot.entry.assume_init_read());
            }
        }
        None
    })
}

#[inline]
fn tls_p256_put(compressed: [u8; 33], entry: CachedP256Point) {
    let idx = (compressed[32] as usize) & (TLS_P256_CACHE_SLOTS - 1);
    #[cfg(test)]
    let cur_epoch = TLS_P256_CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    TLS_P256_POINTS.with(|cell| {
        // SAFETY: `TLS_P256_POINTS` is thread-local and never re-entrantly borrowed
        // inside `tls_p256_put`; `idx < TLS_P256_CACHE_SLOTS` by bitmask; `CachedP256Point`
        // is `Copy` (no drop needed on overwrite).
        unsafe {
            let slot = (*cell.get()).slots.get_unchecked_mut(idx);
            slot.compressed = compressed;
            slot.entry.write(entry);
            #[cfg(test)]
            {
                slot.epoch = cur_epoch;
            }
            slot.occupied = true;
        }
    });
}

impl ValidatedP256Cache {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| {
                P256CacheShard(parking_lot::RwLock::new(
                    std::collections::HashMap::with_hasher(Default::default()),
                ))
            }),
        }
    }

    #[inline]
    fn shard(&self, compressed: &[u8; 33]) -> &P256CacheShard {
        // SAFETY: bitmask guarantees index `< VALIDATED_P256_SHARDS`.
        unsafe {
            self.shards
                .get_unchecked((compressed[32] as usize) & (VALIDATED_P256_SHARDS - 1))
        }
    }

    #[inline]
    pub(super) fn get(&self, compressed: &[u8; 33]) -> Option<CachedP256Point> {
        if let Some(hit) = tls_p256_get(compressed) {
            return Some(hit);
        }
        let hit = self.shard(compressed).0.read().get(compressed).copied();
        if let Some(entry) = hit {
            tls_p256_put(*compressed, entry);
        }
        hit
    }

    #[inline]
    #[cfg(test)]
    pub(super) fn contains_key(&self, compressed: &[u8; 33]) -> bool {
        self.shard(compressed).0.read().contains_key(compressed)
    }

    #[inline]
    pub(super) fn insert(&self, compressed: [u8; 33], entry: CachedP256Point) {
        tls_p256_put(compressed, entry);
        let mut guard = self.shard(&compressed).0.write();
        if guard.len() >= VALIDATED_P256_SHARD_CAP && !guard.contains_key(&compressed) {
            guard.clear();
        }
        guard.insert(compressed, entry);
    }

    #[cfg(test)]
    pub(super) fn clear(&self) {
        TLS_P256_CACHE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
        for shard in &self.shards {
            shard.0.write().clear();
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.shards.iter().map(|shard| shard.0.read().len()).sum()
    }
}

/// Compressed secp256r1 encodings that already passed the on-curve check,
/// mapped to their 65-byte uncompressed SEC1 form.
///
/// Decoding or verifying a stored public key (committee candidates, voter targets,
/// account states, witness keys) is a pure function of its bytes, so a key seen
/// before skips both the finite-field square-root decompression and curve
/// membership check. Only positive results are kept, and each shard clears once
/// it reaches [`VALIDATED_P256_SHARD_CAP`] so that untrusted inputs cannot grow it
/// without bound.
static VALIDATED_P256_POINTS: std::sync::OnceLock<ValidatedP256Cache> = std::sync::OnceLock::new();

pub(super) fn validated_p256_points() -> &'static ValidatedP256Cache {
    VALIDATED_P256_POINTS.get_or_init(ValidatedP256Cache::new)
}

const EC_POINT_MAX_INLINE_LEN: usize = 33;

const HEX_PAIRS_LOWER: [[u8; 2]; 256] = {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut table = [[0u8; 2]; 256];
    let mut i = 0usize;
    while i < 256 {
        table[i] = [DIGITS[i >> 4], DIGITS[i & 0x0f]];
        i += 1;
    }
    table
};

#[inline]
fn fmt_bytes_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let mut buf = [0u8; EC_POINT_MAX_INLINE_LEN * 2];
    let len = bytes.len();
    debug_assert!(len <= EC_POINT_MAX_INLINE_LEN);
    for (i, &b) in bytes.iter().enumerate() {
        let pair = HEX_PAIRS_LOWER[b as usize];
        buf[i * 2] = pair[0];
        buf[i * 2 + 1] = pair[1];
    }
    let s = core::str::from_utf8(&buf[..len * 2]).expect("ASCII hex buffer");
    f.write_str(s)
}

/// Represents a point on an elliptic curve.
///
/// This is the primary type for public keys in Neo. Stored inline in a fixed
/// 33-byte buffer (zero heap allocations on decode, clone, or infinity).
///
/// # Security
/// - Uses constant-time comparison to prevent timing side-channel attacks.
/// - Key material is automatically zeroized when the point is dropped.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct ECPoint {
    /// The curve this point belongs to.
    #[zeroize(skip)]
    pub(super) curve: ECCurve,
    /// Inline compressed representation (33 bytes for secp256r1/k1, 32 for Ed25519,
    /// 1 byte `0x00` for short-Weierstrass infinity). Zeroized on drop.
    bytes: [u8; EC_POINT_MAX_INLINE_LEN],
    /// Active prefix length in `bytes` (`1`, `32`, or `33`).
    len: u8,
}

impl Serialize for ECPoint {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ECPoint", 2)?;
        state.serialize_field("curve", &self.curve)?;
        state.serialize_field("data", self.as_bytes())?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for ECPoint {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawECPoint {
            curve: ECCurve,
            data: Vec<u8>,
        }

        let raw = RawECPoint::deserialize(deserializer)?;
        let infinity = Self::infinity(raw.curve);
        if raw.data.as_slice() == infinity.as_bytes()
            || (matches!(raw.curve, ECCurve::Secp256r1 | ECCurve::Secp256k1)
                && raw.data.as_slice() == [0x00])
        {
            return Ok(infinity);
        }
        Self::from_bytes_with_curve(raw.curve, &raw.data).map_err(serde::de::Error::custom)
    }
}

// Implement constant-time equality comparison to prevent timing attacks.
// This is critical for cryptographic operations where timing differences
// could leak information about secret keys.
impl ConstantTimeEq for ECPoint {
    fn ct_eq(&self, other: &Self) -> subtle::Choice {
        // First check curve equality (not secret, can be variable-time)
        if self.curve != other.curve {
            return subtle::Choice::from(0);
        }
        // Constant-time comparison of the key data
        self.as_bytes().ct_eq(other.as_bytes())
    }
}

impl PartialEq for ECPoint {
    fn eq(&self, other: &Self) -> bool {
        // Use constant-time comparison to prevent timing attacks
        self.ct_eq(other).into()
    }
}

impl Eq for ECPoint {}

// Hash/ordering are defined over the public compressed point bytes to mirror the
// C# implementation (which uses bytewise comparisons). These operations are
// variable-time but only ever apply to public key material, so they do not leak
// secrets. Equality checks for sensitive contexts must use `ct_eq` / `PartialEq`.
impl Hash for ECPoint {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Hash is not timing-sensitive, use normal operations
        self.curve.hash(state);
        self.as_bytes().hash(state);
    }
}

impl fmt::Debug for ECPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ECPoint({:?}, ", self.curve)?;
        fmt_bytes_hex(self.as_bytes(), f)?;
        f.write_str(")")
    }
}

impl fmt::Display for ECPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_bytes_hex(self.as_bytes(), f)
    }
}

impl ECPoint {
    #[inline]
    pub(super) fn from_inline(curve: ECCurve, slice: &[u8]) -> Self {
        debug_assert!(slice.len() <= EC_POINT_MAX_INLINE_LEN);
        let mut bytes = [0u8; EC_POINT_MAX_INLINE_LEN];
        bytes[..slice.len()].copy_from_slice(slice);
        Self {
            curve,
            bytes,
            len: slice.len() as u8,
        }
    }

    /// Creates a new `ECPoint` from bytes with full on-curve validation.
    ///
    /// The input may be compressed (33 bytes for secp256r1/k1) or uncompressed (65 bytes).
    /// Points are stored internally in compressed form for consistency.
    pub fn new(curve: ECCurve, data: Vec<u8>) -> CryptoResult<Self> {
        Self::from_bytes_with_curve(curve, &data)
    }

    /// Parses a public key from bytes with explicit curve selection.
    ///
    /// Accepts compressed (33 bytes) or uncompressed (65 bytes) SEC1 encodings for
    /// secp256r1/k1, and 32-byte encodings for Ed25519. Points are validated to be on
    /// the specified curve and normalized to compressed form.
    pub fn from_bytes_with_curve(curve: ECCurve, data: &[u8]) -> CryptoResult<Self> {
        match curve {
            ECCurve::Secp256r1 => {
                let (compressed, _) = Self::parse_and_cache_p256_point(data)?;
                Ok(Self {
                    curve,
                    bytes: compressed,
                    len: 33,
                })
            }
            #[cfg(feature = "extra-curves")]
            ECCurve::Secp256k1 => {
                let affine = Self::parse_k256_point(data)?;
                let compressed = affine.to_sec1_point(true);
                Ok(Self::from_inline(curve, compressed.as_bytes()))
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Secp256k1 => Err(CryptoError::invalid_point(
                "secp256k1 support requires extra-curves feature",
            )),
            #[cfg(feature = "extra-curves")]
            ECCurve::Ed25519 => {
                let bytes: [u8; 32] = data
                    .try_into()
                    .map_err(|_| CryptoError::invalid_point("Invalid Ed25519 point length"))?;
                Self::validate_ed25519_bytes(&bytes)?;
                Ok(Self::from_inline(curve, &bytes))
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Ed25519 => Err(CryptoError::invalid_point(
                "Ed25519 support requires extra-curves feature",
            )),
        }
    }

    /// Parses a public key from bytes, inferring the curve where possible.
    ///
    /// - 32 bytes: Ed25519
    /// - 33 or 65 bytes: tries secp256r1 first, then secp256k1
    ///
    /// # Warning
    ///
    /// The secp256k1 fallback in this function is **not** appropriate for Neo N3
    /// consensus or transaction-validation paths, which use secp256r1
    /// exclusively.  In those paths, always call
    /// [`decode_compressed_with_curve(ECCurve::Secp256r1, data)`] directly so
    /// that an unexpected secp256k1 key is rejected rather than silently
    /// accepted.
    pub fn from_bytes(data: &[u8]) -> CryptoResult<Self> {
        match data.len() {
            32 => Self::from_bytes_with_curve(ECCurve::Ed25519, data),
            33 | 65 => {
                #[cfg(feature = "extra-curves")]
                {
                    Self::from_bytes_with_curve(ECCurve::Secp256r1, data)
                        .or_else(|_| Self::from_bytes_with_curve(ECCurve::Secp256k1, data))
                }
                #[cfg(not(feature = "extra-curves"))]
                {
                    Self::from_bytes_with_curve(ECCurve::Secp256r1, data)
                }
            }
            _ => Err(CryptoError::invalid_point(format!(
                "Invalid point length: {}",
                data.len()
            ))),
        }
    }

    /// Creates a new `ECPoint` without on-curve validation.
    ///
    /// # Safety
    /// This method skips curve validation and should only be used when the point
    /// is known to be valid (e.g., from trusted internal sources or after prior validation).
    ///
    /// # Warning
    /// Using this with untrusted input can lead to invalid-curve attacks.
    pub fn new_unchecked(curve: ECCurve, data: Vec<u8>) -> CryptoResult<Self> {
        let expected_size = curve.compressed_size();
        if data.len() != expected_size {
            return Err(CryptoError::invalid_point(format!(
                "Invalid point size: expected {expected_size}, got {}",
                data.len()
            )));
        }

        // Validate prefix for secp256r1/k1
        if matches!(curve, ECCurve::Secp256r1 | ECCurve::Secp256k1)
            && data[0] != 0x02
            && data[0] != 0x03
        {
            return Err(CryptoError::invalid_point(
                "Invalid compressed point prefix (expected 0x02 or 0x03)".to_string(),
            ));
        }

        Ok(Self::from_inline(curve, &data))
    }

    /// Creates an `ECPoint` from bytes with explicit curve specification.
    pub fn decode_compressed_with_curve(curve: ECCurve, data: &[u8]) -> CryptoResult<Self> {
        Self::from_bytes_with_curve(curve, data)
    }

    /// Creates an `ECPoint` from bytes, inferring the curve from data length.
    ///
    /// # Deprecated
    /// Use `decode_compressed_with_curve` for explicit curve specification.
    #[deprecated(
        since = "0.7.1",
        note = "Use decode_compressed_with_curve() with explicit curve to avoid curve confusion"
    )]
    pub fn decode_compressed(data: &[u8]) -> CryptoResult<Self> {
        Self::from_bytes(data)
    }

    /// Decodes a secp256r1 (P-256) point (compressed or uncompressed).
    pub fn decode_secp256r1(data: &[u8]) -> CryptoResult<Self> {
        Self::from_bytes_with_curve(ECCurve::Secp256r1, data)
    }

    /// Decodes a secp256k1 point (compressed or uncompressed).
    #[cfg(feature = "extra-curves")]
    pub fn decode_secp256k1(data: &[u8]) -> CryptoResult<Self> {
        Self::from_bytes_with_curve(ECCurve::Secp256k1, data)
    }

    /// Decodes an Ed25519 public key.
    #[cfg(feature = "extra-curves")]
    pub fn decode_ed25519(data: &[u8]) -> CryptoResult<Self> {
        Self::from_bytes_with_curve(ECCurve::Ed25519, data)
    }

    /// Returns the compressed representation of this point.
    pub fn encode_compressed(&self) -> CryptoResult<Vec<u8>> {
        Ok(self.as_bytes().to_vec())
    }

    /// Returns the curve this point belongs to.
    #[must_use]
    pub const fn curve(&self) -> ECCurve {
        self.curve
    }

    /// Returns the raw bytes of this point.
    #[must_use]
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    /// Backward-compatible alias returning the compressed bytes as an owned `Vec<u8>`.
    ///
    /// Neo's Rust codebase historically used an `ECPoint` wrapper that exposed `to_bytes()`.
    /// The canonical representation in this crate is always compressed (except the internal
    /// infinity representation), so this returns the stored bytes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }

    /// Backward-compatible alias returning the encoded bytes as an owned `Vec<u8>`.
    #[must_use]
    pub fn encoded(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }

    /// Backward-compatible helper mirroring the legacy `is_compressed()` API.
    ///
    /// Note: this crate stores points in compressed form for secp256r1/k1 and as raw 32-byte
    /// keys for Ed25519.
    #[must_use]
    pub fn is_compressed(&self) -> bool {
        let data = self.as_bytes();
        match self.curve {
            ECCurve::Secp256r1 | ECCurve::Secp256k1 => {
                data.len() == 33 && matches!(data.first(), Some(0x02 | 0x03))
            }
            ECCurve::Ed25519 => data.len() == 32,
        }
    }

    /// Backward-compatible helper mirroring the legacy `is_valid()` API.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.is_on_curve()
    }

    /// Backward-compatible decoding helper mirroring `ECPoint::decode(data, curve)`.
    pub fn decode(data: &[u8], curve: ECCurve) -> CryptoResult<Self> {
        Self::from_bytes_with_curve(curve, data)
    }

    /// Backward-compatible encoding helper mirroring `ECPoint::encode_point(compressed)`.
    ///
    /// - For secp256r1/k1, returns SEC1 compressed (33 bytes) or uncompressed (65 bytes).
    /// - For Ed25519, returns the 32-byte public key regardless of `compressed`.
    pub fn encode_point(&self, compressed: bool) -> CryptoResult<Vec<u8>> {
        if self.is_infinity() {
            return Ok(self.as_bytes().to_vec());
        }
        if compressed {
            return self.encode_compressed();
        }

        match self.curve {
            ECCurve::Secp256r1 => {
                let (_, cached) = Self::parse_and_cache_p256_point(self.as_bytes())?;
                Ok(cached.uncompressed.to_vec())
            }
            #[cfg(feature = "extra-curves")]
            ECCurve::Secp256k1 => {
                let affine = Self::parse_k256_point(self.as_bytes())?;
                Ok(affine.to_sec1_point(false).as_bytes().to_vec())
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Secp256k1 => Err(CryptoError::invalid_point(
                "secp256k1 support requires extra-curves feature",
            )),
            ECCurve::Ed25519 => Ok(self.as_bytes().to_vec()),
        }
    }

    /// Returns the infinity point (identity element) for the given curve.
    ///
    /// # Note
    /// The infinity point is represented using SEC1 encoding:
    /// - For secp256r1/secp256k1: single byte 0x00
    /// - For Ed25519: 32 zero bytes (Ed25519 identity point)
    ///
    /// This is a special internal representation and should not be serialized
    /// as a regular public key.
    #[must_use]
    pub const fn infinity(curve: ECCurve) -> Self {
        let mut bytes = [0u8; EC_POINT_MAX_INLINE_LEN];
        let len = match curve {
            // SEC1 encoding for point at infinity is a single 0x00 byte
            ECCurve::Secp256r1 | ECCurve::Secp256k1 => 1,
            // RFC 8032 Ed25519 identity point (0, 1) encodes as [0x01, 0x00, ..., 0x00].
            ECCurve::Ed25519 => {
                bytes[0] = 0x01;
                32
            }
        };
        Self { curve, bytes, len }
    }

    /// Checks if this point is the infinity point (identity element).
    ///
    /// # Returns
    /// `true` if this is the point at infinity, `false` otherwise.
    #[must_use]
    pub fn is_infinity(&self) -> bool {
        let data = self.as_bytes();
        match self.curve {
            ECCurve::Secp256r1 | ECCurve::Secp256k1 => {
                // SEC1 infinity is single 0x00 byte, or all zeros (legacy check)
                !data.is_empty()
                    && ((data.len() == 1 && data[0] == 0x00) || data.iter().all(|&b| b == 0))
            }
            ECCurve::Ed25519 => {
                data.len() == 32 && data[0] == 0x01 && data[1..].iter().all(|&b| b == 0)
            }
        }
    }

    /// Returns true if the point is on the declared curve.
    #[must_use]
    pub fn is_on_curve(&self) -> bool {
        Self::validate_on_curve(self.curve, self.as_bytes()).is_ok()
    }

    /// Verifies a signature using this public key.
    ///
    /// For secp256r1/secp256k1, the message should be the message bytes (it will be hashed
    /// with SHA-256 by the underlying ECDSA implementation). For Ed25519, the message is
    /// verified directly.
    pub fn verify_signature(&self, message: &[u8], signature: &[u8]) -> CryptoResult<bool> {
        verify_signature(self.curve, self.as_bytes(), message, signature)
    }

    /// Validates that the given point data represents a valid point on the specified curve.
    ///
    /// # Security
    /// This is critical for preventing invalid-curve attacks where an attacker provides
    /// a point that is not on the expected curve, potentially leaking private key bits.
    fn validate_on_curve(curve: ECCurve, data: &[u8]) -> CryptoResult<()> {
        match curve {
            ECCurve::Secp256r1 => {
                Self::parse_p256_point(data)?;
                Ok(())
            }
            #[cfg(feature = "extra-curves")]
            ECCurve::Secp256k1 => {
                Self::parse_k256_point(data)?;
                Ok(())
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Secp256k1 => Err(CryptoError::invalid_point(
                "secp256k1 support requires extra-curves feature",
            )),
            #[cfg(feature = "extra-curves")]
            ECCurve::Ed25519 => {
                let bytes: [u8; 32] = data.try_into().map_err(|_| {
                    CryptoError::invalid_point("Invalid Ed25519 point length".to_string())
                })?;
                Self::validate_ed25519_bytes(&bytes)
            }
            #[cfg(not(feature = "extra-curves"))]
            ECCurve::Ed25519 => Err(CryptoError::invalid_point(
                "Ed25519 support requires extra-curves feature",
            )),
        }
    }

    #[cfg(feature = "extra-curves")]
    fn validate_ed25519_bytes(bytes: &[u8; 32]) -> CryptoResult<()> {
        // Reject non-canonical y >= 2^255 - 19 and small-order points (matching Ed25519Crypto::verify).
        let mut y = *bytes;
        y[31] &= 0x7f;
        let mut ge_p = true;
        const P: [u8; 32] = [
            0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0x7f,
        ];
        for i in (0..32).rev() {
            if y[i] > P[i] {
                break;
            }
            if y[i] < P[i] {
                ge_p = false;
                break;
            }
        }
        if ge_p {
            return Err(CryptoError::invalid_point(
                "Invalid Ed25519 point: non-canonical encoding",
            ));
        }
        let point = curve25519_dalek::edwards::CompressedEdwardsY(*bytes)
            .decompress()
            .ok_or_else(|| CryptoError::invalid_point("Invalid Ed25519 point"))?;
        if point.compress().as_bytes() != bytes {
            return Err(CryptoError::invalid_point(
                "Invalid Ed25519 point: non-canonical encoding",
            ));
        }
        if point.is_small_order() {
            return Err(CryptoError::invalid_point(
                "Invalid Ed25519 point: small-order point",
            ));
        }
        VerifyingKey::from_bytes(bytes)
            .map_err(|e| CryptoError::invalid_point(format!("Invalid Ed25519 point: {e}")))?;
        Ok(())
    }

    /// Validates and resolves a 33-byte compressed or 65-byte uncompressed secp256r1
    /// public key, reusing the bounded sharded cache of verified points and `VerifyingKey`s.
    pub(super) fn parse_and_cache_p256_point(
        data: &[u8],
    ) -> CryptoResult<([u8; 33], CachedP256Point)> {
        if let Ok(compressed) = <[u8; 33]>::try_from(data) {
            if let Some(cached) = validated_p256_points().get(&compressed) {
                return Ok((compressed, cached));
            }
        } else if data.len() == 65 && data[0] == 0x04 {
            let mut compressed = [0u8; 33];
            compressed[0] = 0x02 | (data[64] & 1);
            compressed[1..].copy_from_slice(&data[1..33]);
            if let Some(cached) = validated_p256_points().get(&compressed)
                && cached.uncompressed.as_slice() == data
            {
                return Ok((compressed, cached));
            }
        }

        let affine = Self::parse_p256_point(data)?;
        let verifying_key = P256VerifyingKey::from_affine(affine).map_err(|e| {
            CryptoError::invalid_point(format!("Invalid secp256r1 public key: {e}"))
        })?;
        let compressed: [u8; 33] = affine
            .to_sec1_point(true)
            .as_bytes()
            .try_into()
            .map_err(|_| CryptoError::invalid_point("Invalid compressed secp256r1 point"))?;
        let uncompressed: [u8; 65] = affine
            .to_sec1_point(false)
            .as_bytes()
            .try_into()
            .map_err(|_| CryptoError::invalid_point("Invalid uncompressed secp256r1 point"))?;
        let entry = CachedP256Point {
            uncompressed,
            verifying_key,
        };
        validated_p256_points().insert(compressed, entry);
        Ok((compressed, entry))
    }

    pub(super) fn parse_p256_point(data: &[u8]) -> CryptoResult<P256AffinePoint> {
        if !is_supported_sec1_point(data) {
            return Err(CryptoError::invalid_point(format!(
                "Invalid secp256r1 SEC1 point encoding (expected 33-byte 0x02/0x03 or 65-byte 0x04, got {} bytes)",
                data.len()
            )));
        }

        let encoded_point = P256Sec1Point::from_bytes(data).map_err(|e| {
            CryptoError::invalid_point(format!("Invalid secp256r1 point encoding: {e}"))
        })?;

        let affine_point: Option<P256AffinePoint> =
            P256AffinePoint::from_sec1_point(&encoded_point).into();

        let Some(point) = affine_point else {
            return Err(CryptoError::invalid_point(
                "Point is not on the secp256r1 curve".to_string(),
            ));
        };

        if bool::from(point.is_identity()) {
            return Err(CryptoError::invalid_point(
                "Point at infinity is not a valid secp256r1 public key".to_string(),
            ));
        }

        Ok(point)
    }

    #[cfg(feature = "extra-curves")]
    pub(super) fn parse_k256_point(data: &[u8]) -> CryptoResult<K256AffinePoint> {
        if !is_supported_sec1_point(data) {
            return Err(CryptoError::invalid_point(format!(
                "Invalid secp256k1 SEC1 point encoding (expected 33-byte 0x02/0x03 or 65-byte 0x04, got {} bytes)",
                data.len()
            )));
        }

        let encoded_point = K256Sec1Point::from_bytes(data).map_err(|e| {
            CryptoError::invalid_point(format!("Invalid secp256k1 point encoding: {e}"))
        })?;

        let affine_point: Option<K256AffinePoint> =
            K256AffinePoint::from_sec1_point(&encoded_point).into();

        let Some(point) = affine_point else {
            return Err(CryptoError::invalid_point(
                "Point is not on the secp256k1 curve".to_string(),
            ));
        };

        if bool::from(point.is_identity()) {
            return Err(CryptoError::invalid_point(
                "Point at infinity is not a valid secp256k1 public key".to_string(),
            ));
        }

        Ok(point)
    }
}

/// Returns true when `data` uses the only SEC1 point encodings accepted by C# `ECPoint.DecodePoint`:
/// 33-byte compressed (`0x02`/`0x03`) or 65-byte uncompressed (`0x04`), rejecting `0x05` (`Tag::Compact`)
/// and `0x06`/`0x07` hybrid forms.
#[inline]
pub(crate) fn is_supported_sec1_point(data: &[u8]) -> bool {
    matches!(
        (data.len(), data.first().copied()),
        (33, Some(0x02 | 0x03)) | (65, Some(0x04))
    )
}

/// Resolves a SEC1 secp256r1 public key (33-byte compressed or 65-byte uncompressed)
/// into its validated `(uncompressed, VerifyingKey)` cache entry.
#[inline]
fn cached_or_decompress_p256_entry(data: &[u8]) -> CryptoResult<CachedP256Point> {
    if data.len() != ECCurve::Secp256r1.compressed_size()
        && data.len() != ECCurve::Secp256r1.uncompressed_size()
    {
        return Err(CryptoError::invalid_key(format!(
            "Invalid secp256r1 public key length: expected {} or {}, got {}",
            ECCurve::Secp256r1.compressed_size(),
            ECCurve::Secp256r1.uncompressed_size(),
            data.len()
        )));
    }
    ECPoint::parse_and_cache_p256_point(data)
        .map(|(_, entry)| entry)
        .map_err(|e| CryptoError::invalid_key(format!("Invalid public key: {e}")))
}

/// Resolves a SEC1 secp256r1 public key (33-byte compressed or 65-byte uncompressed)
/// into its validated 65-byte uncompressed encoding, reusing the bounded cache of
/// already-verified points to skip redundant finite-field square-root decompression.
#[inline]
pub(crate) fn cached_or_decompress_p256_uncompressed(data: &[u8]) -> CryptoResult<[u8; 65]> {
    cached_or_decompress_p256_entry(data).map(|entry| entry.uncompressed)
}

/// Resolves a SEC1 secp256r1 public key (33-byte compressed or 65-byte uncompressed)
/// into its validated `p256::ecdsa::VerifyingKey`, reusing the bounded sharded cache.
#[inline]
pub(crate) fn cached_or_decompress_p256_verifying_key(
    data: &[u8],
) -> CryptoResult<P256VerifyingKey> {
    cached_or_decompress_p256_entry(data).map(|entry| entry.verifying_key)
}
