//! Helper utilities mirroring C# Neo serialization helpers.

use super::Serializable;
#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;
use crate::codec::{BinaryWriter, IoError, IoResult, MemoryReader, var_int};

/// Returns the number of bytes required to encode `value` using Neo variable-length encoding.
#[inline]
#[must_use]
pub const fn get_var_size(value: u64) -> usize {
    var_int::encoded_len(value)
}

/// Convenience wrapper for `usize` inputs.
#[inline]
#[must_use]
pub fn get_var_size_usize(value: usize) -> usize {
    get_var_size(value as u64)
}

/// Returns the size contribution for a byte slice encoded with `write_var_bytes`.
#[inline]
#[must_use]
pub fn get_var_size_bytes(bytes: &[u8]) -> usize {
    get_var_size_usize(bytes.len()) + bytes.len()
}

/// Returns the size contribution for a UTF-8 string encoded with `write_var_string`.
#[inline]
#[must_use]
pub fn get_var_size_str(value: &str) -> usize {
    get_var_size_bytes(value.as_bytes())
}

/// Returns the encoded size of an array of serializable items.
#[inline]
pub fn get_var_size_serializable_slice<T: Serializable>(values: &[T]) -> usize {
    get_var_size_usize(values.len()) + values.iter().map(Serializable::size).sum::<usize>()
}

/// Returns the encoded size of a length-prefixed array whose items use custom sizing.
#[inline]
pub fn get_var_size_for_slice<T, F>(values: &[T], mut item_size: F) -> usize
where
    F: FnMut(&T) -> usize,
{
    get_var_size_usize(values.len()) + values.iter().map(&mut item_size).sum::<usize>()
}

/// Serializes an array of `Serializable` items with a Neo length prefix.
///
/// # Zero-Copy Optimization
///
/// This function pre-calculates the total size needed and reserves buffer capacity
/// upfront to avoid multiple reallocations during serialization, improving performance
/// for large collections.
pub fn serialize_array<T: Serializable>(values: &[T], writer: &mut BinaryWriter) -> IoResult<()> {
    // Pre-calculate total size to avoid reallocations
    let total_size = get_var_size_serializable_slice(values);
    writer.reserve(total_size);

    // Write the data
    writer.write_var_int(values.len() as u64)?;
    for value in values {
        value.serialize(writer)?;
    }
    Ok(())
}

/// Serializes an array with a Neo length prefix and custom item writer.
pub fn serialize_array_with<T, F>(
    values: &[T],
    writer: &mut BinaryWriter,
    mut write_item: F,
) -> IoResult<()>
where
    F: FnMut(&T, &mut BinaryWriter) -> IoResult<()>,
{
    writer.write_var_int(values.len() as u64)?;
    for value in values {
        write_item(value, writer)?;
    }
    Ok(())
}

/// Deserializes an array of `Serializable` items with an upper bound check.
pub fn deserialize_array<T: Serializable>(
    reader: &mut MemoryReader,
    max: usize,
) -> IoResult<Vec<T>> {
    let count = usize::try_from(reader.read_var_int(max as u64)?)
        .map_err(|_| IoError::invalid_data("array length overflows usize"))?;
    if count > max {
        return Err(IoError::invalid_data(format!(
            "array length {count} exceeds maximum {max}"
        )));
    }
    if count == 0 {
        return Ok(Vec::new());
    }

    let mut items = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        items.push(T::deserialize(reader)?);
    }
    Ok(items)
}

/// Deserializes an array with an upper bound check and custom item reader.
pub fn deserialize_array_with<T, F>(
    reader: &mut MemoryReader,
    max: usize,
    mut read_item: F,
) -> IoResult<Vec<T>>
where
    F: FnMut(&mut MemoryReader) -> IoResult<T>,
{
    let count = usize::try_from(reader.read_var_int(max as u64)?)
        .map_err(|_| IoError::invalid_data("array length overflows usize"))?;
    if count > max {
        return Err(IoError::invalid_data(format!(
            "array length {count} exceeds maximum {max}"
        )));
    }
    if count == 0 {
        return Ok(Vec::new());
    }

    let mut items = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        items.push(read_item(reader)?);
    }
    Ok(items)
}

/// Deserializes an array whose length must exactly match `expected`.
///
/// This is useful for Neo wire formats where one vector's length is defined by
/// an earlier field, for example transaction witnesses matching signer count.
pub fn deserialize_exact_array<T: Serializable>(
    reader: &mut MemoryReader,
    expected: usize,
    mismatch_message: &'static str,
) -> IoResult<Vec<T>> {
    let count = usize::try_from(reader.read_var_int(expected as u64)?)
        .map_err(|_| IoError::invalid_data("array length overflows usize"))?;
    if count != expected {
        return Err(IoError::invalid_data(mismatch_message));
    }
    if count == 0 {
        return Ok(Vec::new());
    }

    let mut items = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        items.push(T::deserialize(reader)?);
    }
    Ok(items)
}
