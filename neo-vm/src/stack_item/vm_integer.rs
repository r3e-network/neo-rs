// Copyright (c) 2024 R3E Network
// This file is part of the neo-rs project
// Licensed under the MIT License
// See LICENSE file for details

//! VM integer stack item implementation for the Neo Virtual Machine.
//!
//! Provides a canonical three-tier opaque [`VmInteger`] keeping `StackItem`
//! strictly at 32 bytes (2 items per 64-byte cache line):
//! - `Small(i64)`: register-width integers (0 heap allocations)
//! - `Medium([u64; 2])`: 8-byte-aligned inline `i128` covering `10^18`-decimal
//!   DeFi balances & AMM math (0 heap allocations, no `StackItem` bloat)
//! - `Large(Box<BigInt>)`: rare 129..=256-bit integers.
//!
//! The backing representation enum is private so callers cannot construct
//! non-canonical values that violate tier disjointness invariants.

use crate::StackValue;
use num_bigint::BigInt;
use num_traits::ToPrimitive;

/// Converts an 8-byte-aligned `[u64; 2]` pair back to its signed `i128` value.
#[inline]
#[must_use]
pub const fn medium_to_i128(words: [u64; 2]) -> i128 {
    (words[0] as u128 | ((words[1] as u128) << 64)) as i128
}

/// Packs a signed `i128` into an 8-byte-aligned `[u64; 2]` pair so `VmInteger`
/// stays 24 bytes (align 8) and `StackItem` stays 32 bytes on x86-64/aarch64.
#[inline]
#[must_use]
pub const fn i128_to_medium(value: i128) -> [u64; 2] {
    let raw = value as u128;
    [raw as u64, (raw >> 64) as u64]
}

/// Read-only canonical view of a [`VmInteger`].
#[derive(Debug, Clone, Copy)]
pub enum VmIntegerView<'a> {
    /// Value guaranteed to fit in `i64`.
    Small(i64),
    /// Value guaranteed to fit in `i128` and lie outside `i64`.
    Medium([u64; 2]),
    /// Value guaranteed to lie outside `i128`.
    Large(&'a BigInt),
}

#[derive(Debug, Clone)]
enum VmIntegerRepr {
    Small(i64),
    Medium([u64; 2]),
    Large(Box<BigInt>),
}

/// Opaque canonical VM integer avoiding heap allocation for all values fitting in `i128`.
///
/// Invariant (enforced by private representation): values fitting in `i64` are
/// always stored as `Small`; values fitting in `i128` (outside `i64`) are
/// always stored as `Medium`; only values outside `i128` are stored as `Large`.
#[derive(Debug, Clone)]
pub struct VmInteger(VmIntegerRepr);

impl VmInteger {
    /// Creates a canonical `VmInteger` from an `i64` without heap allocation.
    #[inline]
    #[must_use]
    pub const fn small(value: i64) -> Self {
        Self(VmIntegerRepr::Small(value))
    }

    /// Creates a canonical `VmInteger` from an `i128` without heap allocation.
    #[inline]
    #[must_use]
    pub const fn from_i128(value: i128) -> Self {
        if value >= i64::MIN as i128 && value <= i64::MAX as i128 {
            Self(VmIntegerRepr::Small(value as i64))
        } else {
            Self(VmIntegerRepr::Medium(i128_to_medium(value)))
        }
    }

    /// Creates a canonical `VmInteger` from a [`BigInt`], using inline `Small`/`Medium` when possible.
    #[inline]
    pub fn from_bigint(value: BigInt) -> Self {
        if let Some(small) = value.to_i64() {
            Self(VmIntegerRepr::Small(small))
        } else if let Some(medium) = value.to_i128() {
            Self(VmIntegerRepr::Medium(i128_to_medium(medium)))
        } else {
            Self(VmIntegerRepr::Large(Box::new(value)))
        }
    }

    /// Returns a read-only view over the canonical internal tier.
    #[inline]
    #[must_use]
    pub const fn view(&self) -> VmIntegerView<'_> {
        match &self.0 {
            VmIntegerRepr::Small(v) => VmIntegerView::Small(*v),
            VmIntegerRepr::Medium(w) => VmIntegerView::Medium(*w),
            VmIntegerRepr::Large(v) => VmIntegerView::Large(v),
        }
    }

    /// Returns `true` when stored in the inline `i64` tier.
    #[inline]
    #[must_use]
    pub const fn is_small(&self) -> bool {
        matches!(self.0, VmIntegerRepr::Small(_))
    }

    /// Returns `true` when stored in the inline `i128` (non-`i64`) tier.
    #[inline]
    #[must_use]
    pub const fn is_medium(&self) -> bool {
        matches!(self.0, VmIntegerRepr::Medium(_))
    }

    /// Returns `true` when stored in the boxed `BigInt` (non-`i128`) tier.
    #[inline]
    #[must_use]
    pub const fn is_large(&self) -> bool {
        matches!(self.0, VmIntegerRepr::Large(_))
    }

    /// Returns `true` when stored inline (`Small` or `Medium`) with no heap
    /// allocation or drop glue.
    #[inline(always)]
    #[must_use]
    pub const fn is_inline(&self) -> bool {
        !matches!(self.0, VmIntegerRepr::Large(_))
    }

    /// Returns this value as a [`BigInt`], allocating only for `Medium`/`Large`.
    #[inline]
    pub fn to_bigint(&self) -> BigInt {
        match &self.0 {
            VmIntegerRepr::Small(v) => BigInt::from(*v),
            VmIntegerRepr::Medium(w) => BigInt::from(medium_to_i128(*w)),
            VmIntegerRepr::Large(v) => (**v).clone(),
        }
    }

    /// Consumes this value and returns it as a [`BigInt`].
    #[inline]
    pub fn into_bigint(self) -> BigInt {
        match self.0 {
            VmIntegerRepr::Small(v) => BigInt::from(v),
            VmIntegerRepr::Medium(w) => BigInt::from(medium_to_i128(w)),
            VmIntegerRepr::Large(v) => *v,
        }
    }

    /// Returns whether this integer is zero.
    #[inline]
    pub const fn is_zero(&self) -> bool {
        matches!(self.0, VmIntegerRepr::Small(0))
    }

    /// Returns whether this integer is one.
    #[inline]
    pub const fn is_one(&self) -> bool {
        matches!(self.0, VmIntegerRepr::Small(1))
    }

    /// Returns whether this integer is positive.
    #[inline]
    pub fn is_positive(&self) -> bool {
        match &self.0 {
            VmIntegerRepr::Small(v) => *v > 0,
            VmIntegerRepr::Medium(w) => medium_to_i128(*w) > 0,
            VmIntegerRepr::Large(v) => v.sign() == num_bigint::Sign::Plus,
        }
    }

    /// Returns whether this integer is negative.
    #[inline]
    pub fn is_negative(&self) -> bool {
        match &self.0 {
            VmIntegerRepr::Small(v) => *v < 0,
            VmIntegerRepr::Medium(w) => medium_to_i128(*w) < 0,
            VmIntegerRepr::Large(v) => v.sign() == num_bigint::Sign::Minus,
        }
    }

    /// Returns the minimal NeoVM little-endian two's-complement byte length
    /// (`0` for zero, matching C# `Integer.Zero.GetSpan()`).
    #[inline]
    #[must_use]
    pub fn neo_vm_byte_len(&self) -> usize {
        match &self.0 {
            VmIntegerRepr::Small(v) => crate::encode_integer_fixed(*v).1,
            VmIntegerRepr::Medium(w) => encode_i128_fixed(medium_to_i128(*w)).1,
            VmIntegerRepr::Large(v) => {
                if num_traits::Zero::is_zero(v.as_ref()) {
                    0
                } else {
                    v.to_signed_bytes_le().len()
                }
            }
        }
    }

    /// Returns the minimal NeoVM little-endian two's-complement bytes
    /// (`empty` for zero, matching C# `Integer.GetSpan()`).
    #[must_use]
    pub fn to_neo_vm_bytes(&self) -> Vec<u8> {
        match &self.0 {
            VmIntegerRepr::Small(v) => {
                let (bytes, len) = crate::encode_integer_fixed(*v);
                bytes[..len].to_vec()
            }
            VmIntegerRepr::Medium(w) => {
                let (bytes, len) = encode_i128_fixed(medium_to_i128(*w));
                bytes[..len].to_vec()
            }
            VmIntegerRepr::Large(v) => {
                if num_traits::Zero::is_zero(v.as_ref()) {
                    Vec::new()
                } else {
                    v.to_signed_bytes_le()
                }
            }
        }
    }

    /// Converts this integer into a [`crate::stack_item::vm_bytes::VmBytes`] without
    /// heap allocation for all `Small`/`Medium` (`<= 16`-byte) values.
    #[inline]
    #[must_use]
    pub fn to_vm_bytes(&self) -> crate::stack_item::vm_bytes::VmBytes {
        match &self.0 {
            VmIntegerRepr::Small(v) => {
                let (bytes, len) = crate::encode_integer_fixed(*v);
                crate::stack_item::vm_bytes::VmBytes::from_slice(&bytes[..len])
            }
            VmIntegerRepr::Medium(w) => {
                let (bytes, len) = encode_i128_fixed(medium_to_i128(*w));
                crate::stack_item::vm_bytes::VmBytes::from_slice(&bytes[..len])
            }
            VmIntegerRepr::Large(_) => {
                crate::stack_item::vm_bytes::VmBytes::from_vec(self.to_neo_vm_bytes())
            }
        }
    }

    /// Reads the `index`-th byte of this integer's NeoVM signed little-endian span
    /// without allocating for `Small`/`Medium` values.
    #[inline]
    #[must_use]
    pub fn neo_vm_byte_at(&self, index: usize) -> Option<u8> {
        match &self.0 {
            VmIntegerRepr::Small(v) => {
                let (bytes, len) = crate::encode_integer_fixed(*v);
                (index < len).then(|| bytes[index])
            }
            VmIntegerRepr::Medium(w) => {
                let (bytes, len) = encode_i128_fixed(medium_to_i128(*w));
                (index < len).then(|| bytes[index])
            }
            VmIntegerRepr::Large(_) => self.to_neo_vm_bytes().get(index).copied(),
        }
    }

    /// Returns the minimal little-endian two's-complement byte representation.
    pub fn to_signed_bytes_le(&self) -> Vec<u8> {
        match &self.0 {
            VmIntegerRepr::Small(v) => {
                let le = v.to_le_bytes();
                trim_signed_le(&le, *v >= 0).to_vec()
            }
            VmIntegerRepr::Medium(w) => {
                let v = medium_to_i128(*w);
                let le = v.to_le_bytes();
                trim_signed_le(&le, v >= 0).to_vec()
            }
            VmIntegerRepr::Large(v) => v.to_signed_bytes_le(),
        }
    }

    /// Returns this integer as an `i64` when it fits, otherwise `None`.
    #[inline]
    pub const fn to_i64(&self) -> Option<i64> {
        match &self.0 {
            VmIntegerRepr::Small(v) => Some(*v),
            VmIntegerRepr::Medium(_) | VmIntegerRepr::Large(_) => None,
        }
    }

    /// Returns this integer as an `i128` when it fits, otherwise `None`.
    #[inline]
    pub const fn to_i128(&self) -> Option<i128> {
        match &self.0 {
            VmIntegerRepr::Small(v) => Some(*v as i128),
            VmIntegerRepr::Medium(w) => Some(medium_to_i128(*w)),
            VmIntegerRepr::Large(_) => None,
        }
    }

    /// Returns the mathematical sign of this integer.
    #[inline]
    pub fn sign(&self) -> num_bigint::Sign {
        match &self.0 {
            VmIntegerRepr::Small(v) if *v > 0 => num_bigint::Sign::Plus,
            VmIntegerRepr::Small(v) if *v < 0 => num_bigint::Sign::Minus,
            VmIntegerRepr::Small(_) => num_bigint::Sign::NoSign,
            VmIntegerRepr::Medium(w) if medium_to_i128(*w) > 0 => num_bigint::Sign::Plus,
            VmIntegerRepr::Medium(_) => num_bigint::Sign::Minus,
            VmIntegerRepr::Large(v) => v.sign(),
        }
    }
}

#[inline(always)]
const fn encode_i128_fixed(value: i128) -> ([u8; 16], usize) {
    let bytes = value.to_le_bytes();
    if value == 0 {
        return (bytes, 0);
    }
    let sign_bits = if value > 0 {
        value.leading_zeros()
    } else {
        value.leading_ones()
    };
    let len = 16 - ((sign_bits - 1) / 8) as usize;
    (bytes, len)
}

#[inline]
fn trim_signed_le(le: &[u8], non_negative: bool) -> &[u8] {
    let mut len = le.len();
    if non_negative {
        while len > 1 && le[len - 1] == 0 && (le[len - 2] & 0x80) == 0 {
            len -= 1;
        }
    } else {
        while len > 1 && le[len - 1] == 0xFF && (le[len - 2] & 0x80) != 0 {
            len -= 1;
        }
    }
    &le[..len]
}

impl std::fmt::Display for VmInteger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            VmIntegerRepr::Small(v) => write!(f, "{v}"),
            VmIntegerRepr::Medium(w) => write!(f, "{}", medium_to_i128(*w)),
            VmIntegerRepr::Large(v) => write!(f, "{v}"),
        }
    }
}

impl PartialEq for VmInteger {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (VmIntegerRepr::Small(a), VmIntegerRepr::Small(b)) => a == b,
            (VmIntegerRepr::Medium(a), VmIntegerRepr::Medium(b)) => a == b,
            (VmIntegerRepr::Large(a), VmIntegerRepr::Large(b)) => a == b,
            // Private representation guarantees disjoint numeric ranges across tiers.
            _ => false,
        }
    }
}
impl Eq for VmInteger {}

impl PartialOrd for VmInteger {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for VmInteger {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (&self.0, &other.0) {
            (VmIntegerRepr::Small(a), VmIntegerRepr::Small(b)) => a.cmp(b),
            (VmIntegerRepr::Medium(a), VmIntegerRepr::Medium(b)) => {
                medium_to_i128(*a).cmp(&medium_to_i128(*b))
            }
            (VmIntegerRepr::Large(a), VmIntegerRepr::Large(b)) => a.cmp(b),
            (VmIntegerRepr::Small(_), VmIntegerRepr::Medium(b)) => {
                if medium_to_i128(*b) < 0 {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (VmIntegerRepr::Medium(a), VmIntegerRepr::Small(_)) => {
                if medium_to_i128(*a) < 0 {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (VmIntegerRepr::Small(_) | VmIntegerRepr::Medium(_), VmIntegerRepr::Large(b)) => {
                if b.sign() == num_bigint::Sign::Minus {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (VmIntegerRepr::Large(a), VmIntegerRepr::Small(_) | VmIntegerRepr::Medium(_)) => {
                if a.sign() == num_bigint::Sign::Minus {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
        }
    }
}

impl PartialEq<BigInt> for VmInteger {
    fn eq(&self, other: &BigInt) -> bool {
        match &self.0 {
            VmIntegerRepr::Small(a) => other.to_i64() == Some(*a),
            VmIntegerRepr::Medium(w) => other.to_i128() == Some(medium_to_i128(*w)),
            VmIntegerRepr::Large(a) => **a == *other,
        }
    }
}

/// Converts a [`VmInteger`] into the shared VM [`StackValue`] representation.
#[inline]
pub fn vm_integer_stack_value(value: &VmInteger) -> StackValue {
    match value.to_i64() {
        Some(value) => StackValue::Integer(value),
        None => StackValue::BigInteger(value.to_signed_bytes_le()),
    }
}

/// Converts an integer into the shared VM [`StackValue`] representation.
#[inline]
pub fn vm_integer_from_bigint(value: BigInt) -> StackValue {
    vm_integer_stack_value(&VmInteger::from_bigint(value))
}

impl From<BigInt> for VmInteger {
    fn from(v: BigInt) -> Self {
        Self::from_bigint(v)
    }
}
impl From<i64> for VmInteger {
    fn from(v: i64) -> Self {
        Self::small(v)
    }
}
impl From<i32> for VmInteger {
    fn from(v: i32) -> Self {
        Self::small(v as i64)
    }
}
impl From<u32> for VmInteger {
    fn from(v: u32) -> Self {
        Self::small(v as i64)
    }
}
impl From<u64> for VmInteger {
    fn from(v: u64) -> Self {
        Self::from_i128(i128::from(v))
    }
}
impl From<i128> for VmInteger {
    fn from(v: i128) -> Self {
        Self::from_i128(v)
    }
}
impl From<u128> for VmInteger {
    fn from(v: u128) -> Self {
        if let Ok(med) = i128::try_from(v) {
            Self::from_i128(med)
        } else {
            Self(VmIntegerRepr::Large(Box::new(BigInt::from(v))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StackItem;

    #[test]
    fn boxed_large_keeps_vm_integer_and_stack_item_compact() {
        let int_size = std::mem::size_of::<VmInteger>();
        let item_size = std::mem::size_of::<StackItem>();
        assert!(int_size <= 24, "VmInteger size={int_size}");
        assert!(item_size <= 32, "StackItem size={item_size}");
    }

    #[test]
    fn small_to_signed_bytes_le_matches_bigint_across_boundaries() {
        let samples = [
            0i64,
            1,
            -1,
            127,
            128,
            -128,
            -129,
            255,
            256,
            -256,
            32_767,
            32_768,
            -32_768,
            -32_769,
            i64::from(i32::MIN),
            i64::from(i32::MAX),
            i64::MIN,
            i64::MAX,
        ];
        for sample in samples {
            let vm_int = VmInteger::small(sample);
            assert!(vm_int.is_small());
            assert_eq!(
                vm_int.to_signed_bytes_le(),
                BigInt::from(sample).to_signed_bytes_le(),
                "mismatch for sample {sample}"
            );
        }
        let medium_samples = [
            i128::from(i64::MAX) + 1,
            i128::from(i64::MIN) - 1,
            i128::MAX,
            i128::MIN,
            1_000_000_000_000_000_000_000i128,
            -1_000_000_000_000_000_000_000i128,
        ];
        for sample in medium_samples {
            let vm_int = VmInteger::from_i128(sample);
            assert!(vm_int.is_medium());
            assert_eq!(vm_int.to_i128(), Some(sample));
            assert_eq!(vm_int.to_i64(), None);
            assert_eq!(
                vm_int.to_signed_bytes_le(),
                BigInt::from(sample).to_signed_bytes_le(),
                "mismatch for medium sample {sample}"
            );
        }
    }

    #[test]
    fn mixed_small_medium_and_large_comparisons_stay_exact() {
        let neg_huge = VmInteger::from_bigint(BigInt::from(i128::MIN) - 1);
        let neg_med = VmInteger::from_bigint(BigInt::from(i64::MIN) - 1);
        let pos_med = VmInteger::from_bigint(BigInt::from(i64::MAX) + 1);
        let pos_huge = VmInteger::from_bigint(BigInt::from(i128::MAX) + 1);
        let min_small = VmInteger::small(i64::MIN);
        let max_small = VmInteger::small(i64::MAX);
        let one_small = VmInteger::small(1);
        let zero_from_i128 = VmInteger::from_i128(0);
        let forty_two_from_big = VmInteger::from_bigint(BigInt::from(42));

        assert!(neg_huge.is_large());
        assert!(neg_med.is_medium());
        assert!(pos_med.is_medium());
        assert!(pos_huge.is_large());
        assert!(zero_from_i128.is_small());
        assert!(zero_from_i128.is_zero());
        assert_eq!(zero_from_i128.sign(), num_bigint::Sign::NoSign);
        assert_eq!(forty_two_from_big, VmInteger::small(42));
        assert!(neg_huge < neg_med);
        assert!(neg_med < min_small);
        assert!(min_small < max_small);
        assert!(max_small < pos_med);
        assert!(pos_med < pos_huge);
        assert!(pos_med > one_small);
        assert!(pos_huge > pos_med);
        assert!(neg_med != min_small);
        assert!(pos_med != max_small);
        assert!(one_small.is_one());
        assert!(!pos_med.is_one());
        assert!(!pos_huge.is_one());
        assert_eq!(one_small, BigInt::from(1));
        assert_eq!(pos_med, BigInt::from(i64::MAX) + 1);
        assert_eq!(pos_huge, BigInt::from(i128::MAX) + 1);
    }
}
