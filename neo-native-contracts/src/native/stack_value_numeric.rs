//! Stack-value conversions shared by the native contracts.
//!
//! The VM owns the conversion rules (see `StackValue::to_bigint` and
//! `StackValue::to_bool`); this module only adds the native-contract error
//! surface and the strict boolean a stored state field accepts.

use neo_vm::StackValue;
use num_traits::ToPrimitive;
// Phase 9 (F17): only the `experimental` token-management module converts a
// stack value into a `CoreError`-carrying result.
#[cfg(feature = "experimental")]
use neo_smart_contract::error::CoreError;
#[cfg(feature = "experimental")]
use num_bigint::BigInt;

pub(crate) const MAX_VM_INTEGER_BYTES: usize = 32;

/// Converts a stack value into a `BigInt`, or a native-contract error.
///
/// Phase 9 (F17): consumed only by `native::token_management`, which is gated
/// behind the `experimental` feature.
#[cfg(feature = "experimental")]
pub(crate) fn stack_value_to_bigint_result(value: &StackValue) -> Result<BigInt, CoreError> {
    value
        .to_bigint()
        .ok_or_else(|| CoreError::native_contract("cannot convert stack value to integer"))
}

pub(crate) fn stack_value_to_u32(value: &StackValue) -> Option<u32> {
    value.to_bigint()?.to_u32()
}

/// Reads a stored boolean field.
///
/// Follows the VM truthiness rules, except that a byte string above the VM
/// integer size is rejected instead of being scanned: a state field never
/// carries one, and accepting it would hide a corrupted value.
pub(crate) fn stack_value_to_bool(value: &StackValue) -> Result<bool, String> {
    if matches!(value, StackValue::ByteString(bytes) if bytes.len() > MAX_VM_INTEGER_BYTES) {
        return Err("cannot convert oversized byte string to boolean".to_string());
    }
    Ok(value.to_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_values_convert_to_u32_only_when_in_range() {
        assert_eq!(
            stack_value_to_u32(&StackValue::BigInteger(42u32.to_le_bytes().to_vec())),
            Some(42)
        );
        assert_eq!(stack_value_to_u32(&StackValue::Integer(-1)), None);
        assert_eq!(
            stack_value_to_u32(&StackValue::ByteString(vec![0; MAX_VM_INTEGER_BYTES + 1])),
            None
        );
    }

    #[test]
    fn boolean_fields_follow_vm_truthiness_and_reject_oversized_byte_strings() {
        assert_eq!(stack_value_to_bool(&StackValue::Null), Ok(false));
        assert_eq!(stack_value_to_bool(&StackValue::Integer(0)), Ok(false));
        assert_eq!(stack_value_to_bool(&StackValue::Integer(3)), Ok(true));
        assert_eq!(
            stack_value_to_bool(&StackValue::BigInteger(vec![1, 0])),
            Ok(true)
        );
        assert_eq!(
            stack_value_to_bool(&StackValue::ByteString(vec![0; MAX_VM_INTEGER_BYTES])),
            Ok(false)
        );
        assert_eq!(
            stack_value_to_bool(&StackValue::ByteString(vec![0; MAX_VM_INTEGER_BYTES + 1])),
            Err("cannot convert oversized byte string to boolean".to_string())
        );
        assert_eq!(
            stack_value_to_bool(&StackValue::Buffer(Vec::new())),
            Ok(true)
        );
    }
}
