//! Shared type inspection and conversion semantics for ABI-level NeoVM runtimes.

use alloc::{format, string::String};

use crate::semantics::{arithmetic, comparison, numeric};
use crate::{
    COMPACT_TAG_ARRAY, COMPACT_TAG_BIG_INTEGER, COMPACT_TAG_BOOLEAN, COMPACT_TAG_BUFFER,
    COMPACT_TAG_BYTESTRING, COMPACT_TAG_INTEGER, COMPACT_TAG_INTEROP, COMPACT_TAG_ITERATOR,
    COMPACT_TAG_MAP, COMPACT_TAG_POINTER, COMPACT_TAG_STRUCT, StackValue,
    normalize_stack_item_type_tag,
};

/// Canonical single-byte NeoVM representation of a primitive `Boolean`
/// when converting to `ByteString` or `Buffer` (`false => 0x00`, `true => 0x01`).
#[inline]
#[must_use]
pub const fn boolean_to_byte(value: bool) -> u8 {
    value as u8
}

/// Return whether a value has the requested compact or NeoVM stack item type.
#[must_use]
pub fn is_type(value: &StackValue, type_tag: u8) -> bool {
    match (
        value.compact_type_tag(),
        normalize_stack_item_type_tag(type_tag),
    ) {
        (COMPACT_TAG_BIG_INTEGER, COMPACT_TAG_INTEGER) => true,
        (COMPACT_TAG_ITERATOR, COMPACT_TAG_INTEROP) => true,
        (actual, expected) => actual == expected,
    }
}

/// Convert a public ABI stack value to the requested compact or NeoVM type.
pub fn convert_value(value: StackValue, target_type: u8) -> Result<StackValue, String> {
    if matches!(value, StackValue::Null) {
        match normalize_stack_item_type_tag(target_type) {
            COMPACT_TAG_POINTER
            | COMPACT_TAG_INTEGER
            | COMPACT_TAG_BOOLEAN
            | COMPACT_TAG_BYTESTRING
            | COMPACT_TAG_BUFFER
            | COMPACT_TAG_ARRAY
            | COMPACT_TAG_STRUCT
            | COMPACT_TAG_MAP
            | COMPACT_TAG_INTEROP => return Ok(StackValue::Null),
            other => return Err(format!("CONVERT: unsupported target type {other}")),
        }
    }

    match normalize_stack_item_type_tag(target_type) {
        COMPACT_TAG_POINTER => match value {
            StackValue::Pointer(_) => Ok(value),
            _ => Err("CONVERT: cannot convert to Pointer".into()),
        },
        COMPACT_TAG_INTEGER => convert_to_integer(&value),
        COMPACT_TAG_BOOLEAN => Ok(StackValue::Boolean(comparison::strict_boolean_value(
            &value,
        )?)),
        COMPACT_TAG_BYTESTRING => value
            .convert_to_byte_string_value()
            .ok_or_else(|| "CONVERT: cannot convert to ByteString".into()),
        COMPACT_TAG_BUFFER => value
            .convert_to_buffer_value()
            .ok_or_else(|| "CONVERT: cannot convert to Buffer".into()),
        COMPACT_TAG_ARRAY => match value {
            StackValue::Array(_) => Ok(value),
            StackValue::Struct(items) => Ok(StackValue::Array(items)),
            _ => Err("CONVERT: cannot convert to Array".into()),
        },
        COMPACT_TAG_STRUCT => match value {
            StackValue::Struct(_) => Ok(value),
            StackValue::Array(items) => Ok(StackValue::Struct(items)),
            _ => Err("CONVERT: cannot convert to Struct".into()),
        },
        COMPACT_TAG_MAP => match value {
            StackValue::Map(_) => Ok(value),
            _ => Err("CONVERT: cannot convert to Map".into()),
        },
        COMPACT_TAG_INTEROP => match value {
            StackValue::Interop(_) | StackValue::Iterator(_) => Ok(value),
            _ => Err("CONVERT: cannot convert to Interop".into()),
        },
        other => Err(format!("CONVERT: unsupported target type {other}")),
    }
}

fn convert_to_integer(value: &StackValue) -> Result<StackValue, String> {
    match value {
        StackValue::Integer(value) => Ok(StackValue::Integer(*value)),
        StackValue::Boolean(value) => Ok(StackValue::Integer(i64::from(*value))),
        StackValue::ByteString(bytes)
        | StackValue::BigInteger(bytes)
        | StackValue::Buffer(bytes) => arithmetic::numeric_stack_value(
            numeric::decode_signed_le_bytes_bigint(bytes)?,
            "integer size exceeds maximum",
        ),
        StackValue::Null => Ok(StackValue::Null),
        StackValue::Pointer(_)
        | StackValue::Array(_)
        | StackValue::Struct(_)
        | StackValue::Map(_)
        | StackValue::Interop(_)
        | StackValue::Iterator(_) => Err("CONVERT: cannot convert to Integer".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StackItemType;

    #[test]
    fn iterator_matches_interop_interface_type_tag() {
        assert!(is_type(
            &StackValue::Iterator(7),
            StackItemType::InteropInterface as u8
        ));
    }
}
