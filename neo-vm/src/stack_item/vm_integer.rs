// Copyright (c) 2024 R3E Network
// This file is part of the neo-rs project
// Licensed under the MIT License
// See LICENSE file for details

//! VM integer stack item implementation for the Neo Virtual Machine.
//!
//! Provides the `VmInteger` enum that avoids heap allocation for values fitting in `i64`.

use crate::StackValue;
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};

/// VM integer that avoids heap allocation for values fitting in i64.
#[derive(Debug, Clone)]
pub enum VmInteger {
    /// A small integer stored inline as `i64`.
    Small(i64),
    /// A large integer stored on the heap (boxed to keep `VmInteger` and `StackItem` compact).
    Large(Box<BigInt>),
}

impl VmInteger {
    /// Creates a `VmInteger` from a [`BigInt`], using the small inline form when possible.
    #[inline]
    pub fn from_bigint(value: BigInt) -> Self {
        match value.to_i64() {
            Some(small) => Self::Small(small),
            None => Self::Large(Box::new(value)),
        }
    }

    /// Returns this value as a [`BigInt`], cloning if stored inline.
    #[inline]
    pub fn to_bigint(&self) -> BigInt {
        match self {
            Self::Small(v) => BigInt::from(*v),
            Self::Large(v) => (**v).clone(),
        }
    }

    /// Consumes this value and returns it as a [`BigInt`].
    #[inline]
    pub fn into_bigint(self) -> BigInt {
        match self {
            Self::Small(v) => BigInt::from(v),
            Self::Large(v) => *v,
        }
    }

    /// Returns whether this integer is zero.
    #[inline]
    pub fn is_zero(&self) -> bool {
        match self {
            Self::Small(v) => *v == 0,
            Self::Large(v) => v.is_zero(),
        }
    }

    /// Returns whether this integer is one.
    #[inline]
    pub fn is_one(&self) -> bool {
        match self {
            Self::Small(v) => *v == 1,
            Self::Large(v) => v.to_i64() == Some(1),
        }
    }

    /// Returns whether this integer is positive.
    #[inline]
    pub fn is_positive(&self) -> bool {
        match self {
            Self::Small(v) => *v > 0,
            Self::Large(v) => v.sign() == num_bigint::Sign::Plus,
        }
    }

    /// Returns whether this integer is negative.
    #[inline]
    pub fn is_negative(&self) -> bool {
        match self {
            Self::Small(v) => *v < 0,
            Self::Large(v) => v.sign() == num_bigint::Sign::Minus,
        }
    }

    /// Returns the minimal little-endian two's-complement byte representation.
    pub fn to_signed_bytes_le(&self) -> Vec<u8> {
        match self {
            Self::Small(v) => {
                let le = v.to_le_bytes();
                let mut len = le.len();
                if *v >= 0 {
                    while len > 1 && le[len - 1] == 0 && (le[len - 2] & 0x80) == 0 {
                        len -= 1;
                    }
                } else {
                    while len > 1 && le[len - 1] == 0xFF && (le[len - 2] & 0x80) != 0 {
                        len -= 1;
                    }
                }
                le[..len].to_vec()
            }
            Self::Large(v) => v.to_signed_bytes_le(),
        }
    }

    /// Returns this integer as an `i64` when it fits, otherwise `None`.
    pub fn to_i64(&self) -> Option<i64> {
        match self {
            Self::Small(v) => Some(*v),
            Self::Large(v) => v.to_i64(),
        }
    }

    /// Returns the mathematical sign of this integer.
    pub fn sign(&self) -> num_bigint::Sign {
        match self {
            Self::Small(v) if *v > 0 => num_bigint::Sign::Plus,
            Self::Small(v) if *v < 0 => num_bigint::Sign::Minus,
            Self::Small(_) => num_bigint::Sign::NoSign,
            Self::Large(v) => v.sign(),
        }
    }
}

impl std::fmt::Display for VmInteger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Small(v) => write!(f, "{v}"),
            Self::Large(v) => write!(f, "{v}"),
        }
    }
}

impl PartialEq for VmInteger {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Small(a), Self::Small(b)) => a == b,
            (Self::Large(a), Self::Large(b)) => a == b,
            (Self::Small(a), Self::Large(b)) | (Self::Large(b), Self::Small(a)) => {
                b.to_i64() == Some(*a)
            }
        }
    }
}
impl Eq for VmInteger {}

impl PartialOrd for VmInteger {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for VmInteger {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Small(a), Self::Small(b)) => a.cmp(b),
            (Self::Large(a), Self::Large(b)) => a.cmp(b),
            (Self::Small(a), Self::Large(b)) => match b.to_i64() {
                Some(bv) => a.cmp(&bv),
                None => match b.sign() {
                    num_bigint::Sign::Minus => std::cmp::Ordering::Greater,
                    _ => std::cmp::Ordering::Less,
                },
            },
            (Self::Large(a), Self::Small(b)) => match a.to_i64() {
                Some(av) => av.cmp(b),
                None => match a.sign() {
                    num_bigint::Sign::Minus => std::cmp::Ordering::Less,
                    _ => std::cmp::Ordering::Greater,
                },
            },
        }
    }
}

impl PartialEq<BigInt> for VmInteger {
    fn eq(&self, other: &BigInt) -> bool {
        match self {
            Self::Small(a) => other.to_i64() == Some(*a),
            Self::Large(a) => **a == *other,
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
///
/// The value takes the compact `Integer` form whenever it fits in an `i64`,
/// which is the same rule [`VmInteger`] applies to its own representation, so
/// every producer of a stack value agrees on when a heap form is needed.
#[inline]
pub fn vm_integer_from_bigint(value: BigInt) -> StackValue {
    vm_integer_stack_value(&VmInteger::from_bigint(value))
}

// From impls so StackItem::Integer(x.into()) works for all integer types
impl From<BigInt> for VmInteger {
    fn from(v: BigInt) -> Self {
        Self::from_bigint(v)
    }
}
impl From<i64> for VmInteger {
    fn from(v: i64) -> Self {
        Self::Small(v)
    }
}
impl From<i32> for VmInteger {
    fn from(v: i32) -> Self {
        Self::Small(v as i64)
    }
}
impl From<u32> for VmInteger {
    fn from(v: u32) -> Self {
        Self::Small(v as i64)
    }
}
impl From<u64> for VmInteger {
    fn from(v: u64) -> Self {
        if let Ok(small) = i64::try_from(v) {
            Self::Small(small)
        } else {
            Self::Large(Box::new(BigInt::from(v)))
        }
    }
}
impl From<i128> for VmInteger {
    fn from(v: i128) -> Self {
        if let Ok(small) = i64::try_from(v) {
            Self::Small(small)
        } else {
            Self::Large(Box::new(BigInt::from(v)))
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
        assert!(int_size <= 16, "VmInteger size={int_size}");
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
            let vm_int = VmInteger::Small(sample);
            assert_eq!(
                vm_int.to_signed_bytes_le(),
                BigInt::from(sample).to_signed_bytes_le(),
                "mismatch for sample {sample}"
            );
        }
    }

    #[test]
    fn mixed_small_and_large_comparisons_avoid_allocation_and_stay_exact() {
        let neg_huge = VmInteger::from_bigint(BigInt::from(i64::MIN) - 1);
        let pos_huge = VmInteger::from_bigint(BigInt::from(i64::MAX) + 1);
        let min_small = VmInteger::Small(i64::MIN);
        let max_small = VmInteger::Small(i64::MAX);
        let one_small = VmInteger::Small(1);

        assert!(neg_huge < min_small);
        assert!(min_small < max_small);
        assert!(max_small < pos_huge);
        assert!(pos_huge > one_small);
        assert!(neg_huge != min_small);
        assert!(pos_huge != max_small);
        assert!(one_small.is_one());
        assert!(!pos_huge.is_one());
        assert_eq!(one_small, BigInt::from(1));
        assert_eq!(pos_huge, BigInt::from(i64::MAX) + 1);
    }
}
