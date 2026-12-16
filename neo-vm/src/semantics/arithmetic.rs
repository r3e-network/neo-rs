//! Shared integer arithmetic semantics for ABI-level NeoVM runtimes.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};

use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};

use crate::{StackValue, encode_integer, semantics::numeric};

/// Return the canonical NeoVM integer result representation.
pub(crate) fn numeric_stack_value(
    value: BigInt,
    overflow_message: &str,
) -> Result<StackValue, String> {
    match numeric::integer_result(value, overflow_message)? {
        numeric::IntegerResult::Small(value) => Ok(StackValue::Integer(value)),
        numeric::IntegerResult::Big(bytes) => Ok(StackValue::BigInteger(bytes)),
    }
}

/// Convert a primitive numeric-compatible value into the canonical BigInt form.
pub(crate) fn numeric_bigint(value: StackValue) -> Result<BigInt, String> {
    match value {
        StackValue::Integer(value) => Ok(BigInt::from(value)),
        StackValue::Boolean(value) => Ok(BigInt::from(i32::from(value))),
        StackValue::ByteString(value) | StackValue::BigInteger(value) => {
            numeric::decode_signed_le_bytes_bigint(&value)
        }
        StackValue::Null => Err("expected integer-compatible value".into()),
        StackValue::Buffer(_)
        | StackValue::Pointer(_)
        | StackValue::Array(_)
        | StackValue::Struct(_)
        | StackValue::Map(_)
        | StackValue::Interop(_)
        | StackValue::Iterator(_) => Err("expected integer-compatible value".into()),
    }
}

/// Fast helper extracting an inline `i64` from `Integer` or `Boolean` stack values.
#[inline]
fn small_i64(value: &StackValue) -> Option<i64> {
    match value {
        StackValue::Integer(v) => Some(*v),
        StackValue::Boolean(b) => Some(i64::from(*b)),
        _ => None,
    }
}

/// Bitwise inversion.
pub fn invert_value(value: StackValue) -> Result<StackValue, String> {
    if let Some(v) = small_i64(&value) {
        return Ok(StackValue::Integer(!v));
    }
    let value = numeric_bigint(value).map_err(|error| {
        if error == "expected integer-compatible value" {
            "INVERT expects an integer or boolean".to_string()
        } else {
            error
        }
    })?;
    numeric_stack_value(!value, "integer overflow for INVERT")
}

/// Add two integer-compatible values.
pub fn add_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (StackValue::Integer(l), StackValue::Integer(r)) = (&left, &right)
        && let Some(res) = l.checked_add(*r)
    {
        return Ok(StackValue::Integer(res));
    }
    numeric_stack_value(
        numeric_bigint(left)? + numeric_bigint(right)?,
        "integer overflow for ADD",
    )
}

/// Subtract two integer-compatible values.
pub fn sub_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (StackValue::Integer(l), StackValue::Integer(r)) = (&left, &right)
        && let Some(res) = l.checked_sub(*r)
    {
        return Ok(StackValue::Integer(res));
    }
    numeric_stack_value(
        numeric_bigint(left)? - numeric_bigint(right)?,
        "integer overflow for SUB",
    )
}

/// Multiply two integer-compatible values.
pub fn mul_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (StackValue::Integer(l), StackValue::Integer(r)) = (&left, &right)
        && let Some(res) = l.checked_mul(*r)
    {
        return Ok(StackValue::Integer(res));
    }
    numeric_stack_value(
        numeric_bigint(left)? * numeric_bigint(right)?,
        "integer overflow for MUL",
    )
}

/// Divide two integer-compatible values.
pub fn div_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (StackValue::Integer(l), StackValue::Integer(r)) = (&left, &right) {
        if *r == 0 {
            return Err("division by zero for DIV".into());
        }
        if let Some(res) = l.checked_div(*r) {
            return Ok(StackValue::Integer(res));
        }
    }
    let right = numeric_bigint(right)?;
    if right.is_zero() {
        return Err("division by zero for DIV".into());
    }
    numeric_stack_value(numeric_bigint(left)? / right, "integer overflow for DIV")
}

/// Compute integer remainder for two integer-compatible values.
pub fn modulo_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (StackValue::Integer(l), StackValue::Integer(r)) = (&left, &right) {
        if *r == 0 {
            return Err("division by zero for MOD".into());
        }
        if let Some(res) = l.checked_rem(*r) {
            return Ok(StackValue::Integer(res));
        }
    }
    let right = numeric_bigint(right)?;
    if right.is_zero() {
        return Err("division by zero for MOD".into());
    }
    numeric_stack_value(numeric_bigint(left)? % right, "integer overflow for MOD")
}

/// Negate an integer-compatible value.
pub fn negate_value(value: StackValue) -> Result<StackValue, String> {
    if let StackValue::Integer(v) = &value
        && let Some(res) = v.checked_neg()
    {
        return Ok(StackValue::Integer(res));
    }
    numeric_stack_value(-numeric_bigint(value)?, "integer overflow for NEGATE")
}

/// Return absolute value for an integer-compatible value.
pub fn abs_value(value: StackValue) -> Result<StackValue, String> {
    if let StackValue::Integer(v) = &value
        && let Some(res) = v.checked_abs()
    {
        return Ok(StackValue::Integer(res));
    }
    numeric_stack_value(
        numeric::bigint_abs(numeric_bigint(value)?),
        "integer overflow for ABS",
    )
}

/// Return sign as -1, 0, or 1.
pub fn sign_value(value: StackValue) -> Result<StackValue, String> {
    if let StackValue::Integer(v) = &value {
        return Ok(StackValue::Integer(v.signum()));
    }
    Ok(StackValue::Integer(numeric::bigint_sign(&numeric_bigint(
        value,
    )?)))
}

/// Increment an integer-compatible value.
pub fn inc_value(value: StackValue) -> Result<StackValue, String> {
    if let StackValue::Integer(v) = &value
        && let Some(res) = v.checked_add(1)
    {
        return Ok(StackValue::Integer(res));
    }
    numeric_stack_value(
        numeric_bigint(value)? + BigInt::from(1),
        "integer overflow for INC",
    )
}

/// Decrement an integer-compatible value.
pub fn dec_value(value: StackValue) -> Result<StackValue, String> {
    if let StackValue::Integer(v) = &value
        && let Some(res) = v.checked_sub(1)
    {
        return Ok(StackValue::Integer(res));
    }
    numeric_stack_value(
        numeric_bigint(value)? - BigInt::from(1),
        "integer overflow for DEC",
    )
}

/// Raise `base` to `exponent`.
///
/// NeoVM borrows the shift limit for `POW`: the exponent must fit in an `int`
/// and must be in `0..=MaxShift` (256). This mirrors C#
/// `ExecutionEngineLimits.AssertShift` before `BigInteger.Pow`. The result is
/// still checked against the 32-byte integer limit, exactly like the C#
/// `Integer` constructor. Do not add a pre-flight size estimate here: it
/// changes the accepted language (e.g. `1^1000` and `0^1000` must FAULT on the
/// exponent check, not silently produce a result).
pub fn pow_values(base: StackValue, exponent: StackValue) -> Result<StackValue, String> {
    pow_values_with_max_shift(base, exponent, 256)
}

/// Exponentiation bounded by an explicit `max_shift` limit.
pub fn pow_values_with_max_shift(
    base: StackValue,
    exponent: StackValue,
    max_shift: i32,
) -> Result<StackValue, String> {
    let base_big = numeric_bigint(base)?;
    let exp_big = numeric_bigint(exponent)?;

    let exponent = exp_big
        .to_i32()
        .ok_or_else(|| "exponent too large for POW".to_string())?;
    if max_shift < 0 || !(0..=max_shift).contains(&exponent) {
        return Err("shift count out of range for POW".to_string());
    }
    if base_big.magnitude() >= &num_bigint::BigUint::from(2u32)
        && base_big
            .bits()
            .saturating_sub(1)
            .saturating_mul(exponent as u64)
            >= 256
    {
        return Err("integer overflow for POW".to_string());
    }

    numeric_stack_value(base_big.pow(exponent as u32), "integer overflow for POW")
}

/// Integer square root.
pub fn sqrt_value(value: StackValue) -> Result<StackValue, String> {
    let value = numeric_bigint(value)?;
    if value < BigInt::from(0) {
        return Err("negative value for SQRT".into());
    }
    numeric_stack_value(value.sqrt(), "integer overflow for SQRT")
}

/// Compute `(left * right) % modulus`.
pub fn modmul_values(
    left: StackValue,
    right: StackValue,
    modulus: StackValue,
) -> Result<StackValue, String> {
    let modulus = numeric_bigint(modulus)?;
    if modulus.is_zero() {
        return Err("division by zero for MODMUL".into());
    }
    numeric_stack_value(
        (numeric_bigint(left)? * numeric_bigint(right)?) % modulus,
        "integer overflow for MODMUL",
    )
}

/// Compute `base^exponent % modulus`, including NeoVM modular inverse support.
pub fn modpow_values(
    base: StackValue,
    exponent: StackValue,
    modulus: StackValue,
) -> Result<StackValue, String> {
    let modulus = numeric_bigint(modulus)?;
    if modulus.is_zero() {
        return Err("division by zero for MODPOW".into());
    }
    numeric_stack_value(
        numeric::mod_pow_bigint(numeric_bigint(base)?, numeric_bigint(exponent)?, modulus)?,
        "integer overflow for MODPOW",
    )
}

/// Shift left. The result is always an `Integer` (Gorgon hardfork semantics:
/// a zero shift converts the operand to `Integer` instead of preserving its
/// original stack item type).
pub fn shl_value(value: StackValue, shift: i64) -> Result<StackValue, String> {
    shl_value_with_max_shift(value, shift, 256)
}

/// Shift left bounded by an explicit `max_shift` limit.
pub fn shl_value_with_max_shift(
    value: StackValue,
    shift: i64,
    max_shift: i64,
) -> Result<StackValue, String> {
    if max_shift < 0 || !(0..=max_shift).contains(&shift) {
        return Err("shift count out of range for SHL".into());
    }
    if let Some(v) = small_i64(&value) {
        if shift == 0 {
            return Ok(StackValue::Integer(v));
        }
        if shift < 64 {
            let shifted = v.wrapping_shl(shift as u32);
            if (shifted >> shift) == v {
                return Ok(StackValue::Integer(shifted));
            }
        }
    }
    numeric_stack_value(
        numeric_bigint(value)? << (shift as usize),
        "integer overflow for SHL",
    )
}

/// Arithmetic shift right. The result is always an `Integer` (Gorgon hardfork
/// semantics: a zero shift converts the operand to `Integer` instead of
/// preserving its original stack item type).
pub fn shr_value(value: StackValue, shift: i64) -> Result<StackValue, String> {
    shr_value_with_max_shift(value, shift, 256)
}

/// Arithmetic shift right bounded by an explicit `max_shift` limit.
pub fn shr_value_with_max_shift(
    value: StackValue,
    shift: i64,
    max_shift: i64,
) -> Result<StackValue, String> {
    if max_shift < 0 || !(0..=max_shift).contains(&shift) {
        return Err("shift count out of range for SHR".into());
    }
    if let Some(v) = small_i64(&value) {
        let shifted = if shift >= 64 {
            if v >= 0 { 0 } else { -1 }
        } else {
            v >> shift
        };
        return Ok(StackValue::Integer(shifted));
    }
    numeric_stack_value(
        numeric_bigint(value)? >> (shift as usize),
        "integer overflow for SHR",
    )
}

/// Pre-Gorgon shift left: a zero shift preserves the operand's original type.
pub fn shl_value_pre_gorgon(value: StackValue, shift: i64) -> Result<StackValue, String> {
    shl_value_pre_gorgon_with_max_shift(value, shift, 256)
}

/// Pre-Gorgon shift left bounded by an explicit `max_shift` limit.
pub fn shl_value_pre_gorgon_with_max_shift(
    value: StackValue,
    shift: i64,
    max_shift: i64,
) -> Result<StackValue, String> {
    if max_shift < 0 || !(0..=max_shift).contains(&shift) {
        return Err("shift count out of range for SHL".into());
    }
    if shift == 0 {
        return Ok(value);
    }
    if let Some(v) = small_i64(&value)
        && shift < 64
    {
        let shifted = v.wrapping_shl(shift as u32);
        if (shifted >> shift) == v {
            return Ok(StackValue::Integer(shifted));
        }
    }
    numeric_stack_value(
        numeric_bigint(value)? << (shift as usize),
        "integer overflow for SHL",
    )
}

/// Pre-Gorgon arithmetic shift right: a zero shift preserves the operand's
/// original type.
pub fn shr_value_pre_gorgon(value: StackValue, shift: i64) -> Result<StackValue, String> {
    shr_value_pre_gorgon_with_max_shift(value, shift, 256)
}

/// Pre-Gorgon arithmetic shift right bounded by an explicit `max_shift` limit.
pub fn shr_value_pre_gorgon_with_max_shift(
    value: StackValue,
    shift: i64,
    max_shift: i64,
) -> Result<StackValue, String> {
    if max_shift < 0 || !(0..=max_shift).contains(&shift) {
        return Err("shift count out of range for SHR".into());
    }
    if shift == 0 {
        return Ok(value);
    }
    if let Some(v) = small_i64(&value) {
        let shifted = if shift >= 64 {
            if v >= 0 { 0 } else { -1 }
        } else {
            v >> shift
        };
        return Ok(StackValue::Integer(shifted));
    }
    numeric_stack_value(
        numeric_bigint(value)? >> (shift as usize),
        "integer overflow for SHR",
    )
}

/// Bitwise AND.
pub fn bitwise_and_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (Some(l), Some(r)) = (small_i64(&left), small_i64(&right)) {
        return Ok(StackValue::Integer(l & r));
    }
    bitwise_values(&left, &right, |left, right| left & right)
}

/// Bitwise OR.
pub fn bitwise_or_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (Some(l), Some(r)) = (small_i64(&left), small_i64(&right)) {
        return Ok(StackValue::Integer(l | r));
    }
    bitwise_values(&left, &right, |left, right| left | right)
}

/// Bitwise XOR.
pub fn bitwise_xor_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (Some(l), Some(r)) = (small_i64(&left), small_i64(&right)) {
        return Ok(StackValue::Integer(l ^ r));
    }
    bitwise_values(&left, &right, |left, right| left ^ right)
}

fn bitwise_values<F>(left: &StackValue, right: &StackValue, op: F) -> Result<StackValue, String>
where
    F: Fn(u8, u8) -> u8,
{
    let left_bytes = bitwise_operand_bytes(left)?;
    let right_bytes = bitwise_operand_bytes(right)?;
    bigint_or_integer(numeric::bitwise_signed_bytes(
        &left_bytes,
        &right_bytes,
        op,
    )?)
}

fn bitwise_operand_bytes(value: &StackValue) -> Result<Vec<u8>, String> {
    match value {
        StackValue::Integer(value) => Ok(encode_integer(*value)),
        StackValue::BigInteger(value) | StackValue::ByteString(value) => Ok(value.clone()),
        StackValue::Boolean(value) => Ok(encode_integer(i64::from(*value))),
        StackValue::Null
        | StackValue::Buffer(_)
        | StackValue::Pointer(_)
        | StackValue::Array(_)
        | StackValue::Struct(_)
        | StackValue::Map(_)
        | StackValue::Interop(_)
        | StackValue::Iterator(_) => {
            Err("bitwise op expects primitive numeric or byte string operands".into())
        }
    }
}

fn bigint_or_integer(bytes: Vec<u8>) -> Result<StackValue, String> {
    let trimmed = numeric::trim_le_bytes(bytes);
    Ok(if trimmed.len() <= 8 {
        StackValue::Integer(numeric::bytes_to_integer(&trimmed))
    } else {
        StackValue::BigInteger(trimmed)
    })
}

/// Return the larger integer-compatible value.
pub fn max_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (StackValue::Integer(l), StackValue::Integer(r)) = (&left, &right) {
        return Ok(StackValue::Integer((*l).max(*r)));
    }
    let left = numeric_bigint(left)?;
    let right = numeric_bigint(right)?;
    numeric_stack_value(
        if left > right { left } else { right },
        "integer overflow for MAX",
    )
}

/// Return the smaller integer-compatible value.
pub fn min_values(left: StackValue, right: StackValue) -> Result<StackValue, String> {
    if let (StackValue::Integer(l), StackValue::Integer(r)) = (&left, &right) {
        return Ok(StackValue::Integer((*l).min(*r)));
    }
    let left = numeric_bigint(left)?;
    let right = numeric_bigint(right)?;
    numeric_stack_value(
        if left < right { left } else { right },
        "integer overflow for MIN",
    )
}

/// Return whether `lower <= value < upper`.
pub fn within_values(
    value: StackValue,
    lower: StackValue,
    upper: StackValue,
) -> Result<bool, String> {
    if let (StackValue::Integer(v), StackValue::Integer(lo), StackValue::Integer(hi)) =
        (&value, &lower, &upper)
    {
        return Ok(*v >= *lo && *v < *hi);
    }
    let value = numeric_bigint(value)?;
    let lower = numeric_bigint(lower)?;
    let upper = numeric_bigint(upper)?;
    Ok(value >= lower && value < upper)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shl_zero_shift_yields_integer_gorgon() {
        // R06: post-Gorgon, a zero shift converts the operand to Integer
        // instead of preserving its original stack item type.
        let result = shl_value(StackValue::ByteString(vec![0x01]), 0).unwrap();
        assert!(matches!(result, StackValue::Integer(1)));
    }

    #[test]
    fn shr_zero_shift_yields_integer_gorgon() {
        let result = shr_value(StackValue::ByteString(vec![0x04]), 0).unwrap();
        assert!(matches!(result, StackValue::Integer(4)));
    }

    #[test]
    fn shl_nonzero_shift_yields_integer() {
        let result = shl_value(StackValue::Integer(1), 3).unwrap();
        assert_eq!(result, StackValue::Integer(8));
    }

    #[test]
    fn shl_pre_gorgon_zero_shift_preserves_type() {
        let result = shl_value_pre_gorgon(StackValue::ByteString(vec![0x01]), 0).unwrap();
        assert_eq!(result, StackValue::ByteString(vec![0x01]));
    }

    #[test]
    fn shift_count_out_of_range_faults() {
        assert!(shl_value(StackValue::Integer(1), 257).is_err());
        assert!(shl_value(StackValue::Integer(1), -1).is_err());
    }

    #[test]
    fn pow_uses_the_shift_limit_not_a_bit_estimate() {
        // Identity bases must still be rejected when the exponent exceeds
        // MaxShift: C# calls AssertShift before BigInteger.Pow, so POW(1, 1000)
        // and POW(0, 300) FAULT. An estimated-bits shortcut would accept them.
        assert!(pow_values(StackValue::Integer(1), StackValue::Integer(1000)).is_err());
        assert!(pow_values(StackValue::Integer(0), StackValue::Integer(300)).is_err());
        assert!(pow_values(StackValue::Integer(2), StackValue::Integer(257)).is_err());
        assert!(pow_values(StackValue::Integer(2), StackValue::Integer(-1)).is_err());
    }

    #[test]
    fn pow_accepts_limit_and_enforces_32_byte_integer() {
        assert_eq!(
            pow_values(StackValue::Integer(1), StackValue::Integer(256)).unwrap(),
            StackValue::Integer(1)
        );
        assert_eq!(
            pow_values(StackValue::Integer(-1), StackValue::Integer(255)).unwrap(),
            StackValue::Integer(-1)
        );

        // 2^254 is the largest power of two representable as a 32-byte signed
        // BigInteger; 2^255 needs a leading zero byte (33 bytes) in C# and must
        // therefore FAULT.
        assert!(pow_values(StackValue::Integer(2), StackValue::Integer(254)).is_ok());
        assert!(pow_values(StackValue::Integer(2), StackValue::Integer(255)).is_err());
    }
}
