// Copyright (c) 2024 R3E Network
// This file is part of the neo-rs project
// Licensed under the MIT License
// See LICENSE file for details

//! BigDecimal - Fixed-point decimal arithmetic for Neo N3.
//!
//! This module provides `BigDecimal`, a fixed-point number type with arbitrary
//! precision for handling NEO and GAS token amounts accurately.
//!
//! ## Overview
//!
//! Neo N3 uses 8 decimal places for NEO and GAS token amounts. The `BigDecimal`
//! type ensures precise arithmetic operations without floating-point errors.
//!
//! ## Features
//!
//! - Arbitrary precision integer arithmetic
//! - Fixed decimal place support
//! - Scientific notation parsing
//! - Comparison and ordering
//! - Serialization support
//!
//! ## Example
//!
//! ```rust
//! use neo_primitives::BigDecimal;
//! use num_bigint::BigInt;
//!
//! // Create a BigDecimal with 8 decimal places
//! let amount = BigDecimal::new(BigInt::from(100000000), 8);
//! assert_eq!(amount.to_string(), "1");
//!
//! // Parse from string
//! let parsed = BigDecimal::parse("123.456", 8).unwrap();
//! assert_eq!(parsed.to_string(), "123.456");
//! ```

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;
use crate::error::{PrimitiveError, PrimitiveResult};
use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::{Add, Mul};
use core::str::FromStr;
use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{One, Pow, Signed, Zero};

/// Represents a fixed-point number of arbitrary precision.
#[derive(Debug, Clone, Eq)]
pub struct BigDecimal {
    /// The value of the number.
    value: BigInt,

    /// The number of decimal places.
    decimals: u8,
}

impl Hash for BigDecimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if self.value.is_zero() {
            0i8.hash(state);
            0u8.hash(state);
            return;
        }
        let ten = BigInt::from(10u8);
        let mut value = self.value.clone();
        let mut decimals = self.decimals;
        while decimals > 0 {
            let (q, r) = value.div_rem(&ten);
            if !r.is_zero() {
                break;
            }
            value = q;
            decimals -= 1;
        }
        value.hash(state);
        decimals.hash(state);
    }
}

impl BigDecimal {
    /// Creates a new BigDecimal.
    ///
    /// # Arguments
    ///
    /// * `value` - The value of the number.
    /// * `decimals` - The number of decimal places.
    ///
    /// # Returns
    ///
    /// A new BigDecimal instance.
    pub fn new(value: BigInt, decimals: u8) -> Self {
        Self { value, decimals }
    }

    /// Gets the value of the number.
    ///
    /// # Returns
    ///
    /// The value of the number.
    pub fn value(&self) -> &BigInt {
        &self.value
    }

    /// Gets the number of decimal places.
    ///
    /// # Returns
    ///
    /// The number of decimal places.
    pub fn decimals(&self) -> u8 {
        self.decimals
    }

    /// Gets the sign of the number.
    ///
    /// # Returns
    ///
    /// The sign of the number: -1 for negative, 0 for zero, 1 for positive.
    pub fn sign(&self) -> i8 {
        if self.value.is_zero() {
            0
        } else if self.value.is_negative() {
            -1
        } else {
            1
        }
    }

    /// Changes the decimals of the BigDecimal.
    ///
    /// # Arguments
    ///
    /// * `decimals` - The new decimals field.
    ///
    /// # Returns
    ///
    /// A Result containing either a new BigDecimal with the new number of decimal places or an error.
    pub fn change_decimals(&self, decimals: u8) -> PrimitiveResult<Self> {
        if self.decimals == decimals {
            return Ok(self.clone());
        }

        let value = if self.decimals < decimals {
            // Increase precision
            let factor = BigInt::from(10).pow(decimals - self.decimals);
            self.value.clone() * factor
        } else {
            // Decrease precision
            let factor = BigInt::from(10).pow(self.decimals - decimals);
            let (quotient, remainder) = self.value.clone().div_rem(&factor);

            // Ensure no loss of precision
            if !remainder.is_zero() {
                return Err(PrimitiveError::InvalidData {
                    message: "Cannot change decimals without losing precision".to_string(),
                });
            }

            quotient
        };

        Ok(Self { value, decimals })
    }

    /// Converts to a BigInteger scaled to the requested decimals.
    pub fn to_big_integer(&self, decimals: u8) -> PrimitiveResult<BigInt> {
        let scaled = self.change_decimals(decimals)?;
        Ok(scaled.value)
    }

    /// Try parse a BigDecimal from a string.
    ///
    /// # Arguments
    ///
    /// * `s` - The string to parse.
    /// * `decimals` - The number of decimal places for the result.
    ///
    /// # Returns
    ///
    /// A tuple containing (success, BigDecimal) - success is true if parsing succeeded.
    pub fn try_parse(s: &str, decimals: u8) -> (bool, Self) {
        match Self::parse(s, decimals) {
            Ok(value) => (true, value),
            Err(_) => (false, Self::zero()),
        }
    }

    /// Parses a BigDecimal from a string.
    ///
    /// # Arguments
    ///
    /// * `s` - The string to parse.
    /// * `decimals` - The number of decimal places for the result.
    ///
    /// # Returns
    ///
    /// A Result containing either a new BigDecimal or an error.
    ///
    /// Mirrors C# `Neo.BigDecimal.TryParse` exactly. In particular the trailing
    /// zeros are trimmed **before** the decimal point is removed, so the integer
    /// part is never truncated (e.g. `"100.0"` -> `100.00000000`, not an error).
    pub fn parse(s: &str, decimals: u8) -> PrimitiveResult<Self> {
        if s.len() > 1024 || s.contains('_') {
            return Err(PrimitiveError::InvalidFormat {
                message: "Failed to parse BigDecimal".to_string(),
            });
        }
        let mut e: i32 = 0;
        let mut s = s;

        // Scientific notation. C# parses the exponent with `sbyte.TryParse`.
        if let Some(index) = s.find(['e', 'E']) {
            let exponent =
                s[index + 1..]
                    .trim()
                    .parse::<i8>()
                    .map_err(|_| PrimitiveError::InvalidFormat {
                        message: format!("Invalid exponent in '{s}'"),
                    })?;
            e = exponent as i32;
            s = &s[..index];
        }

        let mut s = s.to_string();

        if let Some(index) = s.find('.') {
            // `TrimEnd('0')` stops at '.', so integer-part zeros are preserved.
            s = s.trim_end_matches('0').to_string();
            e -= s.len() as i32 - index as i32 - 1;
            s.remove(index);
        }

        let ds = e + decimals as i32;
        if ds < 0 {
            return Err(PrimitiveError::InvalidFormat {
                message: format!("Decimal value has more precision than {decimals} decimals"),
            });
        }
        if ds > 0 {
            s.push_str(&"0".repeat(ds as usize));
        }

        let value = BigInt::from_str(&s).map_err(|_| PrimitiveError::InvalidFormat {
            message: format!("Failed to parse BigDecimal from '{s}'"),
        })?;

        Ok(Self::new(value, decimals))
    }
}

impl PartialEq for BigDecimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl PartialOrd for BigDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BigDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        let (left, right) = match self.decimals.cmp(&other.decimals) {
            Ordering::Less => {
                let factor = BigInt::from(10).pow(other.decimals - self.decimals);
                (self.value.clone() * factor, other.value.clone())
            }
            Ordering::Greater => {
                let factor = BigInt::from(10).pow(self.decimals - other.decimals);
                (self.value.clone(), other.value.clone() * factor)
            }
            Ordering::Equal => (self.value.clone(), other.value.clone()),
        };

        left.cmp(&right)
    }
}

impl fmt::Display for BigDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.decimals == 0 {
            return write!(f, "{}", self.value);
        }

        let divisor = BigInt::from(10).pow(self.decimals);
        let (quotient, mut remainder) = self.value.clone().div_rem(&divisor);

        // Handle negative remainders
        let is_negative = remainder.is_negative();
        if is_negative {
            remainder = -remainder;
        }

        let remainder_str = remainder.to_string();
        let padding = self.decimals as usize - remainder_str.len();
        let remainder_str = format!("{}{remainder_str}", "0".repeat(padding));

        // Trim trailing zeros
        let remainder_str = remainder_str.trim_end_matches('0');

        if remainder_str.is_empty() {
            write!(f, "{quotient}")
        } else {
            let sign = if is_negative && quotient.is_zero() {
                "-"
            } else {
                ""
            };
            write!(f, "{sign}{quotient}.{remainder_str}")
        }
    }
}

impl FromStr for BigDecimal {
    type Err = PrimitiveError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s, 8)
    }
}

impl Add for BigDecimal {
    type Output = Self;

    fn add(self, other: Self) -> Self::Output {
        // Normalize to the same number of decimals
        let max_decimals = self.decimals.max(other.decimals);
        let self_normalized = self.change_decimals(max_decimals).unwrap_or(self);
        let other_normalized = other.change_decimals(max_decimals).unwrap_or(other);

        // Add the values
        Self {
            value: self_normalized.value + other_normalized.value,
            decimals: max_decimals,
        }
    }
}

impl BigDecimal {
    /// Checked fixed-point multiplication rejecting `decimals` overflow above `u8::MAX`.
    pub fn checked_mul(&self, other: &Self) -> PrimitiveResult<Self> {
        let decimals = self.decimals.checked_add(other.decimals).ok_or_else(|| {
            PrimitiveError::InvalidFormat {
                message: "BigDecimal decimals overflow".to_string(),
            }
        })?;
        Ok(Self {
            value: &self.value * &other.value,
            decimals,
        })
    }
}

impl Mul for BigDecimal {
    type Output = Self;

    fn mul(self, other: Self) -> Self::Output {
        // Multiply the values and add decimals without panicking or wrapping on u8 overflow.
        let product = self.value * other.value;
        if let Some(decimals) = self.decimals.checked_add(other.decimals) {
            Self {
                value: product,
                decimals,
            }
        } else {
            let overflow =
                u32::from(self.decimals) + u32::from(other.decimals) - u32::from(u8::MAX);
            let scale = BigInt::from(10u32).pow(overflow);
            Self {
                value: product / scale,
                decimals: u8::MAX,
            }
        }
    }
}

impl Zero for BigDecimal {
    fn zero() -> Self {
        Self::new(BigInt::zero(), 0)
    }

    fn is_zero(&self) -> bool {
        self.value.is_zero()
    }
}

impl One for BigDecimal {
    fn one() -> Self {
        Self::new(BigInt::one(), 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // No extra imports needed for these unit tests

    #[test]
    fn test_big_decimal_new() {
        let bd = BigDecimal::new(BigInt::from(123), 2);
        assert_eq!(bd.value(), &BigInt::from(123));
        assert_eq!(bd.decimals(), 2);
    }
    #[test]
    fn test_big_decimal_sign() {
        let positive = BigDecimal::new(BigInt::from(123), 2);
        let zero = BigDecimal::new(BigInt::from(0), 2);
        let negative = BigDecimal::new(BigInt::from(-123), 2);
        assert_eq!(positive.sign(), 1);
        assert_eq!(zero.sign(), 0);
        assert_eq!(negative.sign(), -1);
    }
    #[test]
    fn test_big_decimal_change_decimals() {
        let bd = BigDecimal::new(BigInt::from(123), 2);
        // Increase precision
        let increased = bd.change_decimals(4).unwrap();
        assert_eq!(increased.value(), &BigInt::from(12300));
        assert_eq!(increased.decimals(), 4);
        // Decrease precision with no remainder
        let bd = BigDecimal::new(BigInt::from(12300), 4);
        let decreased = bd.change_decimals(2).unwrap();
        assert_eq!(decreased.value(), &BigInt::from(123));
        assert_eq!(decreased.decimals(), 2);
        let bd = BigDecimal::new(BigInt::from(1234), 3);
        let result = bd.change_decimals(2);
        assert!(result.is_err());
    }
    #[test]
    fn test_big_decimal_parse() {
        // Simple integer
        let bd = BigDecimal::parse("123", 2).unwrap();
        assert_eq!(bd.value(), &BigInt::from(12300));
        assert_eq!(bd.decimals(), 2);
        // Decimal
        let bd = BigDecimal::parse("123.45", 2).unwrap();
        assert_eq!(bd.value(), &BigInt::from(12345));
        assert_eq!(bd.decimals(), 2);
        // Scientific notation
        let bd = BigDecimal::parse("1.2345e2", 2).unwrap();
        assert_eq!(bd.value(), &BigInt::from(12345));
        assert_eq!(bd.decimals(), 2);
        // Negative
        let bd = BigDecimal::parse("-123.45", 2).unwrap();
        assert_eq!(bd.value(), &BigInt::from(-12345));
        assert_eq!(bd.decimals(), 2);
    }
    #[test]
    fn test_big_decimal_display() {
        // Integer
        let bd = BigDecimal::new(BigInt::from(123), 0);
        assert_eq!(bd.to_string(), "123");
        // With decimals
        let bd = BigDecimal::new(BigInt::from(12345), 2);
        assert_eq!(bd.to_string(), "123.45");
        // With trailing zeros
        let bd = BigDecimal::new(BigInt::from(12300), 2);
        assert_eq!(bd.to_string(), "123");
        // Negative
        let bd = BigDecimal::new(BigInt::from(-12345), 2);
        assert_eq!(bd.to_string(), "-123.45");
    }

    #[test]
    fn test_big_decimal_to_big_integer() {
        let amount = BigDecimal::parse("1.23456789", 9).expect("parse");
        let result = amount.to_big_integer(9).expect("bigint");
        assert_eq!(result, BigInt::from(1234567890u64));

        let amount = BigDecimal::parse("1.23456789", 18).expect("parse");
        let result = amount.to_big_integer(18).expect("bigint");
        let expected = BigInt::from_str("1234567890000000000").expect("bigint");
        assert_eq!(result, expected);

        let amount = BigDecimal::parse("1.23456789", 9).expect("parse");
        let result = amount.to_big_integer(4);
        assert!(result.is_err());
    }
    #[test]
    fn test_big_decimal_comparison() {
        let bd1 = BigDecimal::new(BigInt::from(12345), 2);
        let bd2 = BigDecimal::new(BigInt::from(12345), 2);
        let bd3 = BigDecimal::new(BigInt::from(12346), 2);
        let bd4 = BigDecimal::new(BigInt::from(123450), 3);
        assert_eq!(bd1, bd2);
        assert!(bd1 < bd3);
        assert_eq!(bd1, bd4);
    }

    #[test]
    fn phase2c_big_decimal_mul_handles_decimal_overflow() {
        let a = BigDecimal::new(BigInt::from(100), 200);
        let b = BigDecimal::new(BigInt::from(200), 100);
        assert!(a.checked_mul(&b).is_err());
        let prod = a * b;
        assert_eq!(prod.decimals(), u8::MAX);
    }

    #[test]
    fn test_big_decimal_hash_eq_invariant() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::Hasher as _;
        let hash_of = |bd: &BigDecimal| {
            let mut h = DefaultHasher::new();
            bd.hash(&mut h);
            h.finish()
        };
        let a = BigDecimal::new(BigInt::from(100), 2);
        let b = BigDecimal::new(BigInt::from(1), 0);
        assert_eq!(a, b);
        assert_eq!(hash_of(&a), hash_of(&b));

        let z1 = BigDecimal::new(BigInt::from(0), 2);
        let z2 = BigDecimal::new(BigInt::from(0), 0);
        assert_eq!(z1, z2);
        assert_eq!(hash_of(&z1), hash_of(&z2));
    }

    #[test]
    fn parse_rejects_underscores() {
        for bad in ["1.2_3", "1.5_", "1_000", "1e1_0"] {
            assert!(BigDecimal::parse(bad, 8).is_err(), "expected err for {bad}");
        }
        let huge = "1".repeat(1025);
        assert!(BigDecimal::parse(&huge, 8).is_err());
    }
}
