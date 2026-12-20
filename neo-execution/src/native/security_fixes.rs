// Copyright (C) 2015-2025 The Neo Project.
//
// security_fixes.rs - Security utilities and patches for native contracts
//
//! Security utilities for native contracts
//!
//! Stateless overflow-checking arithmetic and input validation helpers.
//! Consensus-divergent reentrancy locks and test-only state validators are
//! intentionally absent: Neo N3 permits re-entrant `onNEP17Payment` and
//! `_deploy` callbacks, and unit tests must run the same rules as production.

use crate::error::{CoreError, CoreResult};
use num_bigint::BigInt;
use num_traits::{Signed, Zero};

/// Safe arithmetic operations for native contracts
#[derive(Debug)]
pub struct SafeArithmetic;

impl SafeArithmetic {
    /// Safely add two BigInt values, checking for overflow
    pub fn safe_add(a: &BigInt, b: &BigInt) -> CoreResult<BigInt> {
        // BigInt in Rust has arbitrary precision, so overflow isn't a concern
        // However, we check for negative results in contexts where they shouldn't occur
        Ok(a + b)
    }

    /// Safely subtract two BigInt values, checking the result doesn't go negative
    pub fn safe_sub(a: &BigInt, b: &BigInt) -> CoreResult<BigInt> {
        let result = a - b;
        if result.is_negative() {
            return Err(CoreError::native_contract(
                "Subtraction would result in negative value".to_string(),
            ));
        }
        Ok(result)
    }

    /// Safely multiply two BigInt values
    pub fn safe_mul(a: &BigInt, b: &BigInt) -> CoreResult<BigInt> {
        Ok(a * b)
    }

    /// Safely divide two BigInt values
    pub fn safe_div(a: &BigInt, b: &BigInt) -> CoreResult<BigInt> {
        if b.is_zero() {
            return Err(CoreError::native_contract("Division by zero"));
        }
        Ok(a / b)
    }

    /// Check if addition would overflow (for fixed-size integers)
    pub fn check_add_overflow<T>(a: T, b: T) -> CoreResult<T>
    where
        T: num_traits::CheckedAdd + Copy + std::fmt::Display,
    {
        a.checked_add(&b)
            .ok_or_else(|| CoreError::native_contract(format!("Addition overflow: {a} + {b}")))
    }

    /// Check if subtraction would underflow
    pub fn check_sub_underflow<T>(a: T, b: T) -> CoreResult<T>
    where
        T: num_traits::CheckedSub + Copy + std::fmt::Display,
    {
        a.checked_sub(&b)
            .ok_or_else(|| CoreError::native_contract(format!("Subtraction underflow: {a} - {b}")))
    }

    /// Check if multiplication would overflow
    pub fn check_mul_overflow<T>(a: T, b: T) -> CoreResult<T>
    where
        T: num_traits::CheckedMul + Copy + std::fmt::Display,
    {
        a.checked_mul(&b).ok_or_else(|| {
            CoreError::native_contract(format!("Multiplication overflow: {a} * {b}"))
        })
    }

    /// Validate that a balance change is safe
    pub fn validate_balance_change(
        current: &BigInt,
        delta: &BigInt,
        allow_negative: bool,
    ) -> CoreResult<BigInt> {
        if delta.is_negative() && !allow_negative {
            let abs_delta = -delta;
            if current < &abs_delta {
                return Err(CoreError::native_contract(
                    "Insufficient balance for operation".to_string(),
                ));
            }
        }
        Ok(current + delta)
    }

    /// Validate that total supply after change is valid
    pub fn validate_total_supply_change(current: &BigInt, delta: &BigInt) -> CoreResult<BigInt> {
        let new_supply = current + delta;
        if new_supply.is_negative() {
            return Err(CoreError::native_contract(
                "Total supply cannot be negative".to_string(),
            ));
        }
        Ok(new_supply)
    }
}

/// Permission validation utilities
#[derive(Debug)]
pub struct PermissionValidator;

impl PermissionValidator {
    /// Validate that a value is within a valid range
    pub fn validate_range<T>(value: T, min: T, max: T, name: &str) -> CoreResult<()>
    where
        T: PartialOrd + std::fmt::Display,
    {
        if value < min || value > max {
            return Err(CoreError::native_contract(format!(
                "{name} must be between {min} and {max}, got {value}"
            )));
        }
        Ok(())
    }

    /// Validate that an amount is non-negative
    pub fn validate_non_negative(amount: &BigInt, name: &str) -> CoreResult<()> {
        if amount.is_negative() {
            return Err(CoreError::native_contract(format!(
                "{name} cannot be negative"
            )));
        }
        Ok(())
    }

    /// Validate that an amount is positive
    pub fn validate_positive(amount: &BigInt, name: &str) -> CoreResult<()> {
        if *amount <= BigInt::zero() {
            return Err(CoreError::native_contract(format!(
                "{name} must be positive"
            )));
        }
        Ok(())
    }

    /// Validate account hash format
    pub fn validate_account_hash(data: &[u8]) -> CoreResult<()> {
        if data.len() != 20 {
            return Err(CoreError::native_contract(format!(
                "Account hash must be 20 bytes, got {}",
                data.len()
            )));
        }
        Ok(())
    }

    /// Validate public key format
    pub fn validate_public_key(data: &[u8]) -> CoreResult<()> {
        if data.len() != 33 {
            return Err(CoreError::native_contract(format!(
                "Public key must be 33 bytes, got {}",
                data.len()
            )));
        }
        // Check first byte is valid (0x02 or 0x03 for compressed keys)
        if data[0] != 0x02 && data[0] != 0x03 {
            return Err(CoreError::native_contract(
                "Invalid public key format: first byte must be 0x02 or 0x03".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_sub_rejects_negative_result() {
        let a = BigInt::from(100);
        let b = BigInt::from(50);
        let result = SafeArithmetic::safe_sub(&a, &b);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), BigInt::from(50));

        // Should fail for negative result
        let c = BigInt::from(100);
        let result = SafeArithmetic::safe_sub(&b, &c);
        assert!(result.is_err());
    }

    #[test]
    fn validate_balance_change_rejects_overdraft() {
        let current = BigInt::from(100);
        let delta = BigInt::from(-50);
        let result = SafeArithmetic::validate_balance_change(&current, &delta, false);
        assert!(result.is_ok());

        // Should fail if not allowing negative
        let delta = BigInt::from(-150);
        let result = SafeArithmetic::validate_balance_change(&current, &delta, false);
        assert!(result.is_err());

        // Should succeed if allowing negative
        let result = SafeArithmetic::validate_balance_change(&current, &delta, true);
        assert!(result.is_ok());
    }

    #[test]
    fn validate_total_supply_change_rejects_negative_total() {
        let current = BigInt::from(100);
        let delta = BigInt::from(-50);
        let result = SafeArithmetic::validate_total_supply_change(&current, &delta);
        assert!(result.is_ok());

        // Should fail if negative
        let delta = BigInt::from(-150);
        let result = SafeArithmetic::validate_total_supply_change(&current, &delta);
        assert!(result.is_err());
    }

    #[test]
    fn validate_range() {
        assert!(PermissionValidator::validate_range(50u32, 0, 100, "test").is_ok());
        assert!(PermissionValidator::validate_range(150u32, 0, 100, "test").is_err());
        assert!(PermissionValidator::validate_range(0u32, 1, 100, "test").is_err());
    }

    #[test]
    fn validate_account_hash_enforces_length() {
        assert!(PermissionValidator::validate_account_hash(&[0u8; 20]).is_ok());
        assert!(PermissionValidator::validate_account_hash(&[0u8; 19]).is_err());
        assert!(PermissionValidator::validate_account_hash(&[0u8; 21]).is_err());
    }

    #[test]
    fn validate_public_key_enforces_prefix_and_length() {
        let mut valid_key = vec![0x02u8];
        valid_key.extend_from_slice(&[0u8; 32]);
        assert!(PermissionValidator::validate_public_key(&valid_key).is_ok());

        let mut valid_key2 = vec![0x03u8];
        valid_key2.extend_from_slice(&[0u8; 32]);
        assert!(PermissionValidator::validate_public_key(&valid_key2).is_ok());

        // Invalid first byte
        let mut invalid_key = vec![0x04u8];
        invalid_key.extend_from_slice(&[0u8; 32]);
        assert!(PermissionValidator::validate_public_key(&invalid_key).is_err());

        // Wrong length
        assert!(PermissionValidator::validate_public_key(&[0x02u8; 32]).is_err());
    }
}
