//! Stack-value conversion helpers local to TokenManagement.
//!
//! Migrated from
//! `neo-core/src/smart_contract/native/token_management/stack_value.rs`.
//!
//! Import adaptation:
//! - `crate::error::CoreError` -> `neo_smart_contract::error::CoreError`
//! - `crate::neo_vm::StackItem` -> `neo_vm::StackItem`
//! - `crate::smart_contract::native::stack_value_numeric::*`
//!   -> `crate::native::stack_value_numeric::*`

use crate::native::stack_value_numeric::stack_value_to_bool as read_bool;
use neo_smart_contract::error::CoreError;
use neo_vm::StackItem;
use neo_vm::StackValue;
use num_bigint::BigInt;

/// Reads a stored boolean field as a `CoreError`-carrying result.
pub(super) fn stack_value_to_bool(value: &StackValue) -> Result<bool, CoreError> {
    read_bool(value).map_err(CoreError::native_contract)
}

pub(super) fn stack_value_to_bytes(value: &StackValue) -> Result<Vec<u8>, CoreError> {
    value
        .to_byte_string_bytes()
        .ok_or_else(|| CoreError::native_contract("cannot convert stack value to byte array"))
}

pub(super) fn bigint_stack_value(value: &BigInt) -> StackValue {
    StackValue::BigInteger(value.to_signed_bytes_le())
}

pub(super) fn stack_item_to_stack_value(
    stack_item: StackItem,
    context: &str,
) -> Result<StackValue, CoreError> {
    StackValue::try_from(stack_item).map_err(|err| {
        CoreError::native_contract(format!("failed to convert {context} StackItem: {err}"))
    })
}

pub(super) fn stack_value_to_stack_item(
    stack_value: StackValue,
    context: &str,
) -> Result<StackItem, CoreError> {
    StackItem::try_from(stack_value).map_err(|err| {
        CoreError::native_contract(format!("failed to convert {context} StackValue: {err}"))
    })
}
