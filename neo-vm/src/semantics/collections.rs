//! Shared collection semantics for ABI-level NeoVM runtimes.

use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};

use crate::{
    MAX_ITEM_SIZE, StackValue, new_array_default_value_for_neovm_type_tag, semantics::numeric,
};

/// Convert a primitive NeoVM value into an index used by collection opcodes.
pub fn collection_index_value(value: &StackValue) -> Result<i64, String> {
    match value {
        StackValue::Integer(value) => Ok(*value),
        StackValue::Boolean(value) => Ok(i64::from(*value)),
        StackValue::ByteString(value) | StackValue::BigInteger(value) => {
            numeric::decode_signed_le_bytes_i64(value)
        }
        _ => Err("expected integer-compatible collection index".into()),
    }
}

/// Validate a NeoVM primitive map key.
pub fn validate_map_key_value(key: &StackValue) -> Result<(), String> {
    match key {
        StackValue::Integer(_) | StackValue::Boolean(_) => Ok(()),
        StackValue::BigInteger(value) => {
            if value.len() > numeric::MAX_INTEGER_SIZE {
                Err("map key integer exceeds maximum size".into())
            } else {
                Ok(())
            }
        }
        StackValue::ByteString(value) => {
            if value.len() > 64 {
                Err("map key exceeds maximum size".into())
            } else {
                Ok(())
            }
        }
        _ => Err("map key must be primitive".into()),
    }
}

/// Compare primitive map keys by NeoVM map-key equality rules.
#[must_use]
pub fn primitive_key_equal(left: &StackValue, right: &StackValue) -> bool {
    match (left, right) {
        (StackValue::Integer(left), StackValue::Integer(right)) => left == right,
        (StackValue::Integer(small), StackValue::BigInteger(big))
        | (StackValue::BigInteger(big), StackValue::Integer(small)) => {
            num_bigint::BigInt::from(*small) == num_bigint::BigInt::from_signed_bytes_le(big)
        }
        (StackValue::BigInteger(left), StackValue::BigInteger(right)) => {
            num_bigint::BigInt::from_signed_bytes_le(left)
                == num_bigint::BigInt::from_signed_bytes_le(right)
        }
        (StackValue::Boolean(left), StackValue::Boolean(right)) => left == right,
        (StackValue::ByteString(left), StackValue::ByteString(right)) => left == right,
        _ => false,
    }
}

/// Return the index for a primitive map key.
pub fn map_entry_index(
    pairs: &[(StackValue, StackValue)],
    key: &StackValue,
) -> Result<Option<usize>, String> {
    map_entry_index_by(pairs, key, primitive_key_equal, validate_map_key_value)
}

/// Return the index for a primitive map key using caller-owned value storage.
pub fn map_entry_index_by<T>(
    pairs: &[(T, T)],
    key: &T,
    mut key_equal: impl FnMut(&T, &T) -> bool,
    mut validate_key: impl FnMut(&T) -> Result<(), String>,
) -> Result<Option<usize>, String> {
    validate_key(key)?;
    Ok(pairs
        .iter()
        .position(|(candidate, _)| key_equal(candidate, key)))
}

/// Create a null-filled array of at most `max_items` items.
///
/// Collection constructors in C# reject counts larger than the engine's
/// `ExecutionEngineLimits.MaxStackSize` before allocating; without the check a
/// script can request an arbitrary allocation (e.g. `NEWARRAY` with
/// `i32::MAX`) and abort the node.
pub fn new_array(count: i64, max_items: usize) -> Result<StackValue, String> {
    let count = bounded_collection_count(count, max_items, "NEWARRAY: negative count")?;
    Ok(StackValue::Array(vec![StackValue::Null; count]))
}

/// Create a type-filled array using NeoVM `NEWARRAY_T` defaults, of at most
/// `max_items` (`MaxStackSize`) items.
pub fn new_array_t(count: i64, type_tag: u8, max_items: usize) -> Result<StackValue, String> {
    let count = bounded_collection_count(count, max_items, "NEWARRAY_T: negative count")?;
    Ok(StackValue::Array(vec![
        new_array_default_value_for_neovm_type_tag(type_tag);
        count
    ]))
}

/// Create a null-filled struct of at most `max_items` (`MaxStackSize`) items.
pub fn new_struct(count: i64, max_items: usize) -> Result<StackValue, String> {
    let count = bounded_collection_count(count, max_items, "NEWSTRUCT: negative count")?;
    Ok(StackValue::Struct(vec![StackValue::Null; count]))
}

fn bounded_collection_count(
    count: i64,
    max_items: usize,
    negative_message: &'static str,
) -> Result<usize, String> {
    let count = non_negative_count(count, negative_message)?;
    if count > max_items {
        return Err(format!(
            "collection size {count} exceeds MaxStackSize {max_items}"
        ));
    }
    Ok(count)
}

/// Create a zero-filled buffer, bounding allocation by `max_item_size`.
pub fn new_buffer_with_limit(size: i64, max_item_size: usize) -> Result<StackValue, String> {
    let size = non_negative_count(size, "NEWBUFFER: negative size")?;
    if size > max_item_size {
        return Err("buffer size exceeds MaxItemSize".into());
    }
    Ok(StackValue::Buffer(vec![0u8; size]))
}

/// Create a zero-filled buffer.
pub fn new_buffer(size: i64) -> Result<StackValue, String> {
    new_buffer_with_limit(size, MAX_ITEM_SIZE)
}

/// Create an empty ordered map.
#[must_use]
pub fn new_map() -> StackValue {
    StackValue::Map(Vec::new())
}

/// Append a value to an array or struct.
pub fn append(collection: &mut StackValue, value: StackValue) -> Result<(), String> {
    match collection {
        StackValue::Array(items) | StackValue::Struct(items) => {
            items.push(value);
            Ok(())
        }
        _ => Err("APPEND: top-1 is not an array or struct".into()),
    }
}

/// Set a collection item.
pub fn set_item(
    collection: &mut StackValue,
    key: StackValue,
    value: StackValue,
) -> Result<(), String> {
    match collection {
        StackValue::Array(items) | StackValue::Struct(items) => {
            let idx = array_index(
                &key,
                "SETITEM: non-integer index for array/struct",
                "SETITEM: index out of range",
            )?;
            if idx >= items.len() {
                return Err("SETITEM: index out of range".into());
            }
            items[idx] = value;
            Ok(())
        }
        StackValue::Map(pairs) => {
            if let Some(index) = map_entry_index(pairs, &key)? {
                pairs[index].1 = value;
                return Ok(());
            }
            pairs.push((key, value));
            Ok(())
        }
        StackValue::Buffer(bytes) => {
            let idx = buffer_index(&key, "SETITEM: buffer requires integer key and value")?;
            let StackValue::Integer(value) = value else {
                return Err("SETITEM: buffer requires integer key and value".into());
            };
            if idx >= bytes.len() {
                return Err("SETITEM: buffer index out of range".into());
            }
            {
                bytes[idx] = value as u8;
            }
            Ok(())
        }
        _ => Err("SETITEM: not a collection".into()),
    }
}

/// Pick an item from a collection-like value.
pub fn pick_item(collection: &StackValue, key: &StackValue) -> Result<StackValue, String> {
    match collection {
        StackValue::Array(items) | StackValue::Struct(items) => {
            let Some(index) = non_negative_index(collection_index_value(key)?) else {
                return Err("PICKITEM: index out of range".into());
            };
            items
                .get(index)
                .cloned()
                .ok_or_else(|| "PICKITEM: index out of range".into())
        }
        StackValue::Map(pairs) => {
            let Some(index) = map_entry_index(pairs, key)? else {
                return Err("PICKITEM: key not found in map".into());
            };
            Ok(pairs[index].1.clone())
        }
        StackValue::ByteString(bytes) => pick_byte(bytes, key, "PICKITEM: byte index out of range"),
        StackValue::Buffer(bytes) => pick_byte(bytes, key, "PICKITEM: buffer index out of range"),
        StackValue::Integer(_) | StackValue::BigInteger(_) | StackValue::Boolean(_) => {
            let bytes = primitive_memory(collection);
            pick_byte(&bytes, key, "PICKITEM: byte index out of range")
        }
        _ => Err("PICKITEM: unsupported types".into()),
    }
}

/// Remove a key from a mutable collection.
pub fn remove(collection: &mut StackValue, key: &StackValue) -> Result<(), String> {
    match collection {
        StackValue::Array(items) | StackValue::Struct(items) => {
            let idx = array_index(
                key,
                "REMOVE: non-integer index for array/struct",
                "REMOVE: index out of range",
            )?;
            if idx >= items.len() {
                return Err("REMOVE: index out of range".into());
            }
            items.remove(idx);
            Ok(())
        }
        StackValue::Map(pairs) => {
            if let Some(index) = map_entry_index(pairs, key)? {
                pairs.remove(index);
            }
            Ok(())
        }
        _ => Err("REMOVE: not a collection".into()),
    }
}

/// Return the NeoVM byte length of a primitive boolean (`1` byte: `[0x00]` or `[0x01]`).
#[inline]
#[must_use]
pub const fn primitive_boolean_byte_len() -> usize {
    1
}

/// Return the NeoVM byte length of a primitive integer from its canonical byte length.
#[inline]
#[must_use]
pub const fn primitive_integer_byte_len(canonical_byte_len: usize) -> usize {
    canonical_byte_len
}

/// Return collection/string/buffer size.
pub fn size(value: &StackValue) -> Result<i64, String> {
    match value {
        StackValue::Array(items) | StackValue::Struct(items) => Ok(items.len() as i64),
        StackValue::Map(pairs) => Ok(pairs.len() as i64),
        StackValue::ByteString(bytes) | StackValue::Buffer(bytes) => Ok(bytes.len() as i64),
        StackValue::Integer(_) | StackValue::BigInteger(_) | StackValue::Boolean(_) => {
            Ok(primitive_memory(value).len() as i64)
        }
        _ => Err("SIZE: unsupported type".into()),
    }
}

/// Return whether a key exists in a collection-like value.
pub fn has_key(collection: &StackValue, key: &StackValue) -> Result<bool, String> {
    has_key_with_limit(collection, key, Some(MAX_ITEM_SIZE))
}

/// Pre-Gorgon HASKEY: no `MaxItemSize` bound (Neo PR #543).
pub fn has_key_pre_gorgon(collection: &StackValue, key: &StackValue) -> Result<bool, String> {
    has_key_with_limit(collection, key, None)
}

/// Return whether a key exists in a collection-like value, enforcing an optional `MaxItemSize` bound.
pub fn has_key_with_limit(
    collection: &StackValue,
    key: &StackValue,
    max_item_size: Option<usize>,
) -> Result<bool, String> {
    match collection {
        StackValue::Array(items) | StackValue::Struct(items) => {
            let index = has_key_index(key, max_item_size)?;
            Ok(index < items.len())
        }
        StackValue::Map(pairs) => Ok(map_entry_index(pairs, key)?.is_some()),
        StackValue::ByteString(bytes) | StackValue::Buffer(bytes) => {
            let index = has_key_index(key, max_item_size)?;
            Ok(index < bytes.len())
        }
        _ => Err("HASKEY: unsupported types".into()),
    }
}

/// Normalized HASKEY array/string index.
///
/// Post-Gorgon C# `JumpTable.HasKey` faults when the index is negative **or**
/// `index >= engine.Limits.MaxItemSize` — not merely when it is out of range
/// of the collection. Pre-Gorgon only rejects negative/out-of-range values.
fn has_key_index(key: &StackValue, max_item_size: Option<usize>) -> Result<usize, String> {
    let index = collection_index_value(key)?;
    if index < 0 {
        return Err("HASKEY: negative index".into());
    }
    if i32::try_from(index).is_err() {
        return Err("HASKEY: index out of range".into());
    }
    if let Some(limit) = max_item_size
        && index as usize >= limit
    {
        return Err("HASKEY: index exceeds MaxItemSize".into());
    }
    non_negative_index(index).ok_or_else(|| "HASKEY: index out of range".into())
}

/// Return map keys as an array.
pub fn keys(value: StackValue) -> Result<StackValue, String> {
    match value {
        StackValue::Map(pairs) => Ok(StackValue::Array(
            pairs.into_iter().map(|(key, _)| key).collect(),
        )),
        _ => Err("KEYS: not a map".into()),
    }
}

/// Return map values or array/struct values as an array.
pub fn values(value: StackValue) -> Result<StackValue, String> {
    match value {
        StackValue::Map(pairs) => Ok(StackValue::Array(
            pairs.into_iter().map(|(_, value)| value).collect(),
        )),
        StackValue::Array(items) | StackValue::Struct(items) => Ok(StackValue::Array(items)),
        _ => Err("VALUES: not a map or array".into()),
    }
}

/// Pack already ordered values as an array.
#[must_use]
pub fn pack(items: Vec<StackValue>) -> StackValue {
    StackValue::Array(items)
}

/// Unpack array/struct/map values followed by their count.
pub fn unpack(value: StackValue) -> Result<Vec<StackValue>, String> {
    match value {
        StackValue::Array(mut items) | StackValue::Struct(mut items) => {
            let count = items.len() as i64;
            items.push(StackValue::Integer(count));
            Ok(items)
        }
        StackValue::Map(pairs) => {
            let count = pairs.len() as i64;
            let mut out = Vec::with_capacity(pairs.len() * 2 + 1);
            for (key, val) in pairs {
                out.push(val);
                out.push(key);
            }
            out.push(StackValue::Integer(count));
            Ok(out)
        }
        _ => Err("UNPACK: not an array, struct, or map".into()),
    }
}

/// Reverse an array or struct in place.
pub fn reverse_items(collection: &mut StackValue) -> Result<(), String> {
    match collection {
        StackValue::Array(items) | StackValue::Struct(items) => {
            items.reverse();
            Ok(())
        }
        _ => Err("REVERSEITEMS: not an array or struct".into()),
    }
}

/// Clear array, struct, or map items.
pub fn clear_items(collection: &mut StackValue) -> Result<(), String> {
    match collection {
        StackValue::Array(items) | StackValue::Struct(items) => {
            items.clear();
            Ok(())
        }
        StackValue::Map(pairs) => {
            pairs.clear();
            Ok(())
        }
        _ => Err("CLEARITEMS: not a collection".into()),
    }
}

/// Pop one item from an Array or Struct collection.
pub fn pop_item(value: StackValue) -> Result<Vec<StackValue>, String> {
    match value {
        StackValue::Array(mut items) => items
            .pop()
            .map(|value| vec![value])
            .ok_or_else(|| "POPITEM: array is empty".into()),
        StackValue::Struct(mut items) => items
            .pop()
            .map(|value| vec![value])
            .ok_or_else(|| "POPITEM: struct is empty".into()),
        _ => Err("POPITEM: not an array or struct".into()),
    }
}

/// Pack values as a struct.
#[must_use]
pub fn pack_struct(items: Vec<StackValue>) -> StackValue {
    StackValue::Struct(items)
}

/// Pack key/value pairs as a map.
#[must_use]
pub fn pack_map(pairs: Vec<(StackValue, StackValue)>) -> StackValue {
    StackValue::Map(pairs)
}

/// Reads a stack count operand; a negative one is reported with `error`.
pub(crate) fn non_negative_count(value: i64, error: impl Into<String>) -> Result<usize, String> {
    usize::try_from(value).map_err(|_| error.into())
}

fn non_negative_index(value: i64) -> Option<usize> {
    usize::try_from(value).ok()
}

fn array_index(
    key: &StackValue,
    type_error: &'static str,
    range_error: &'static str,
) -> Result<usize, String> {
    let index = collection_index_value(key).map_err(|_| type_error.to_string())?;
    non_negative_index(index).ok_or_else(|| range_error.into())
}

fn buffer_index(key: &StackValue, type_error: &'static str) -> Result<usize, String> {
    let index = collection_index_value(key).map_err(|_| type_error.to_string())?;
    non_negative_index(index).ok_or_else(|| "SETITEM: buffer index out of range".into())
}

fn pick_byte(
    bytes: &[u8],
    key: &StackValue,
    range_error: &'static str,
) -> Result<StackValue, String> {
    let Some(index) = non_negative_index(collection_index_value(key)?) else {
        return Err(range_error.into());
    };
    bytes
        .get(index)
        .map(|value| StackValue::Integer(i64::from(*value)))
        .ok_or_else(|| range_error.into())
}

fn primitive_memory(value: &StackValue) -> Vec<u8> {
    match value {
        StackValue::Integer(_) | StackValue::BigInteger(_) | StackValue::Boolean(_) => value
            .to_byte_string_bytes()
            .expect("primitive values have byte-string memory"),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_key_negative_index_faults() {
        // R07: both executors must fault on a negative index (official
        // Gorgon behavior), not answer `false`.
        let array = StackValue::Array(vec![StackValue::Integer(1)]);
        assert!(has_key(&array, &StackValue::Integer(-1)).is_err());

        let bytes = StackValue::ByteString(vec![0xAA, 0xBB]);
        assert!(has_key(&bytes, &StackValue::Integer(-1)).is_err());
    }

    #[test]
    fn has_key_valid_indices() {
        let array = StackValue::Array(vec![StackValue::Integer(1)]);
        assert_eq!(has_key(&array, &StackValue::Integer(0)), Ok(true));
        assert_eq!(has_key(&array, &StackValue::Integer(1)), Ok(false));

        let bytes = StackValue::ByteString(vec![0xAA, 0xBB]);
        assert_eq!(has_key(&bytes, &StackValue::Integer(1)), Ok(true));
    }

    #[test]
    fn has_key_index_beyond_max_item_size_faults() {
        // F-NEW-1: C# `JumpTable.HasKey` throws when `index >= Limits.MaxItemSize`
        // (131070) even if the collection is tiny; the pre-fix Rust returned
        // `Ok(false)`, a constructible divergence from the reference VM.
        let array = StackValue::Array(vec![StackValue::Integer(1)]);
        assert!(has_key(&array, &StackValue::Integer(MAX_ITEM_SIZE as i64)).is_err());

        let bytes = StackValue::ByteString(vec![0xAA, 0xBB]);
        assert!(has_key(&bytes, &StackValue::Integer(MAX_ITEM_SIZE as i64 + 1)).is_err());

        // Boundary sanity: the largest in-range index still answers `false`.
        assert_eq!(
            has_key(&array, &StackValue::Integer(MAX_ITEM_SIZE as i64 - 1)),
            Ok(false)
        );
    }

    #[test]
    fn pre_gorgon_haskey_skips_max_item_size_bound() {
        let bytes = StackValue::ByteString(vec![0xAA]);
        assert!(has_key(&bytes, &StackValue::Integer(MAX_ITEM_SIZE as i64)).is_err());
        assert_eq!(
            has_key_pre_gorgon(&bytes, &StackValue::Integer(MAX_ITEM_SIZE as i64)),
            Ok(false)
        );
        assert!(has_key_pre_gorgon(&bytes, &StackValue::Integer(-1)).is_err());
    }

    #[test]
    fn collection_constructors_enforce_max_stack_size() {
        // C# JumpTable.Compound rejects counts above Limits.MaxStackSize before
        // allocating. Without this an attacker can request i32::MAX items and
        // abort the process.
        const MAX_STACK_SIZE: usize = 2 * 1024;
        assert!(new_array(MAX_STACK_SIZE as i64 + 1, MAX_STACK_SIZE).is_err());
        assert!(new_array(i64::from(i32::MAX), MAX_STACK_SIZE).is_err());
        assert!(new_array_t(MAX_STACK_SIZE as i64 + 1, 0x00, MAX_STACK_SIZE).is_err());
        assert!(new_struct(MAX_STACK_SIZE as i64 + 1, MAX_STACK_SIZE).is_err());
        assert!(new_array(MAX_STACK_SIZE as i64, MAX_STACK_SIZE).is_ok());
        assert!(new_array_t(MAX_STACK_SIZE as i64, 0x00, MAX_STACK_SIZE).is_ok());
        assert!(new_struct(MAX_STACK_SIZE as i64, MAX_STACK_SIZE).is_ok());
        // The bound is the engine's configured limit, not a constant.
        assert!(new_array(5, 4).is_err());
        assert!(new_array(MAX_STACK_SIZE as i64 + 1, MAX_STACK_SIZE + 1).is_ok());
    }

    #[test]
    fn map_keys_reject_null_and_support_big_integers() {
        assert!(validate_map_key_value(&StackValue::Null).is_err());
        assert!(validate_map_key_value(&StackValue::BigInteger(vec![0xff; 33])).is_err());

        let mut big = vec![0u8; 10];
        big[0] = 0x01;
        big[9] = 0x02;
        assert!(validate_map_key_value(&StackValue::BigInteger(big.clone())).is_ok());

        let small_encoded = StackValue::BigInteger(vec![42, 0]);
        assert!(primitive_key_equal(
            &StackValue::Integer(42),
            &small_encoded
        ));
        assert!(primitive_key_equal(
            &StackValue::BigInteger(big.clone()),
            &StackValue::BigInteger(big)
        ));
        assert!(!primitive_key_equal(&StackValue::Null, &StackValue::Null));
    }
}
