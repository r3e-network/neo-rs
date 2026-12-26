#![allow(unsafe_code)]
//! `MemoryReader` - matches C# Neo.IO.MemoryReader exactly

#[cfg(not(feature = "std"))]
use alloc::{string::String, string::ToString, vec::Vec};
use core::str;
#[cfg(feature = "std")]
use std::io;

use thiserror::Error;

use crate::codec::var_int::read_var_int_prefix;

/// Errors that can occur while reading Neo binary data.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IoError {
    /// The stream does not contain enough data or contains malformed data.
    #[error("format error")]
    Format,
    /// The stream contained bytes that are not valid UTF-8.
    #[error("invalid utf-8 data")]
    InvalidUtf8,
    /// The stream contained data that failed a semantic validation.
    #[error("{context}: {value}")]
    InvalidData {
        /// Description of the validation that failed.
        context: String,
        /// The invalid value that was encountered.
        value: String,
    },
    /// Wrapper around lower-level I/O errors when writing.
    #[cfg(feature = "std")]
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Result alias for IO operations within Neo.IO.
pub type IoResult<T> = Result<T, IoError>;

macro_rules! read_int_primitives {
    ($(($name:ident, $value_type:ty, $length:expr, $conv:ident);)+) => {
        $(
            #[doc = concat!("Reads the fixed-width primitive for `", stringify!($name), "`.")]
            #[inline]
            pub fn $name(&mut self) -> IoResult<$value_type> {
                let raw: [u8; $length] = self.read_array()?;
                Ok(<$value_type>::$conv(raw))
            }
        )+
    };
}

/// Memory reader matching C# Neo.IO.MemoryReader.
#[derive(Debug, Clone, Copy)]
pub struct MemoryReader<'a> {
    buffer: &'a [u8],
    position: usize,
}

impl<'a> MemoryReader<'a> {
    /// Creates a new `MemoryReader` (C# constructor)
    #[must_use]
    pub const fn new(buffer: &'a [u8]) -> Self {
        Self {
            buffer,
            position: 0,
        }
    }

    /// Gets the current position (C# Position property)
    #[must_use]
    pub const fn position(&self) -> usize {
        self.position
    }

    /// Returns the full underlying byte slice backing this reader.
    #[inline]
    #[must_use]
    pub const fn as_slice(&self) -> &'a [u8] {
        self.buffer
    }

    /// Sets the reader position (C# Position setter)
    pub fn set_position(&mut self, position: usize) -> IoResult<()> {
        if position > self.buffer.len() {
            Err(IoError::Format)
        } else {
            self.position = position;
            Ok(())
        }
    }

    /// Returns the total length of the backing buffer
    #[must_use]
    pub const fn len(&self) -> usize {
        self.buffer.len()
    }

    /// Returns true when the backing buffer contains zero bytes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// Returns the number of unread bytes remaining in the buffer.
    #[inline]
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.buffer.len().saturating_sub(self.position)
    }

    /// Reads exactly `N` bytes into a fixed-size array.
    #[inline]
    pub fn read_array<const N: usize>(&mut self) -> IoResult<[u8; N]> {
        let pos = self.position;
        if self.buffer.len() - pos < N {
            return Err(IoError::Format);
        }
        self.position = pos + N;
        // SAFETY: `self.position <= self.buffer.len()` is a structural invariant
        // and we just verified `self.buffer.len() - pos >= N`, so reading `N`
        // bytes starting at `self.buffer.as_ptr().add(pos)` is in-bounds.
        Ok(unsafe { core::ptr::read_unaligned(self.buffer.as_ptr().add(pos).cast::<[u8; N]>()) })
    }

    #[inline]
    fn read_slice(&mut self, length: usize) -> IoResult<&'a [u8]> {
        let pos = self.position;
        if self.buffer.len() - pos < length {
            return Err(IoError::Format);
        }
        let end = pos + length;
        self.position = end;
        // SAFETY: `pos <= end <= self.buffer.len()` was just verified.
        Ok(unsafe { self.buffer.get_unchecked(pos..end) })
    }

    /// Reads a sequence of bytes and returns them as a borrowed slice (zero-copy).
    ///
    /// This is more efficient than `read_bytes` when you don't need an owned vector.
    #[inline]
    pub fn read_bytes_ref(&mut self, length: usize) -> IoResult<&'a [u8]> {
        self.read_slice(length)
    }

    /// Reads a sequence of bytes and returns them as an owned vector.
    #[inline]
    pub fn read_bytes(&mut self, length: usize) -> IoResult<Vec<u8>> {
        Ok(self.read_slice(length)?.to_vec())
    }

    /// Peeks at the next byte without advancing position (C# Peek)
    #[inline]
    pub fn peek(&self) -> IoResult<u8> {
        let pos = self.position;
        if pos >= self.buffer.len() {
            return Err(IoError::Format);
        }
        // SAFETY: `pos < self.buffer.len()` was just verified.
        Ok(unsafe { *self.buffer.get_unchecked(pos) })
    }

    /// Reads a boolean (C# `ReadBoolean`)
    #[inline]
    pub fn read_boolean(&mut self) -> IoResult<bool> {
        match self.read_byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(IoError::Format),
        }
    }

    /// Alias for `read_boolean` for API parity with legacy code.
    #[inline]
    pub fn read_bool(&mut self) -> IoResult<bool> {
        self.read_boolean()
    }

    /// Reads a signed byte (C# `ReadSByte`)
    #[inline]
    pub fn read_sbyte(&mut self) -> IoResult<i8> {
        Ok(self.read_byte()? as i8)
    }

    /// Reads a single unsigned byte.
    #[inline]
    pub fn read_byte(&mut self) -> IoResult<u8> {
        let pos = self.position;
        if pos >= self.buffer.len() {
            return Err(IoError::Format);
        }
        self.position = pos + 1;
        // SAFETY: `pos < self.buffer.len()` was just verified.
        Ok(unsafe { *self.buffer.get_unchecked(pos) })
    }

    read_int_primitives! {
        (read_int16, i16, 2, from_le_bytes);
        (read_int16_big_endian, i16, 2, from_be_bytes);
        (read_uint16, u16, 2, from_le_bytes);
        (read_uint16_big_endian, u16, 2, from_be_bytes);
        (read_int32, i32, 4, from_le_bytes);
        (read_int32_big_endian, i32, 4, from_be_bytes);
        (read_uint32, u32, 4, from_le_bytes);
        (read_uint32_big_endian, u32, 4, from_be_bytes);
        (read_int64, i64, 8, from_le_bytes);
        (read_int64_big_endian, i64, 8, from_be_bytes);
        (read_uint64, u64, 8, from_le_bytes);
        (read_uint64_big_endian, u64, 8, from_be_bytes);
    }

    /// Alias for `read_byte` (C# `ReadByte` vs `ReadUInt8` naming differences).
    #[inline]
    pub fn read_u8(&mut self) -> IoResult<u8> {
        self.read_byte()
    }

    /// Alias for `read_int16`.
    #[inline]
    pub fn read_i16(&mut self) -> IoResult<i16> {
        self.read_int16()
    }

    /// Alias for `read_uint16` to mirror the C# API more closely.
    #[inline]
    pub fn read_u16(&mut self) -> IoResult<u16> {
        self.read_uint16()
    }

    /// Alias for `read_int32`.
    #[inline]
    pub fn read_i32(&mut self) -> IoResult<i32> {
        self.read_int32()
    }

    /// Alias for `read_uint32` to mirror the C# API more closely.
    #[inline]
    pub fn read_u32(&mut self) -> IoResult<u32> {
        self.read_uint32()
    }

    /// Alias for `read_int64`.
    #[inline]
    pub fn read_i64(&mut self) -> IoResult<i64> {
        self.read_int64()
    }

    /// Alias for `read_uint64` to mirror the C# API more closely.
    #[inline]
    pub fn read_u64(&mut self) -> IoResult<u64> {
        self.read_uint64()
    }

    /// Reads a variable-length integer (C# `ReadVarInt`)
    #[inline]
    pub fn read_var_int(&mut self, max: u64) -> IoResult<u64> {
        let pos = self.position;
        if pos >= self.buffer.len() {
            return Err(IoError::Format);
        }
        // SAFETY: `pos < self.buffer.len()` was just verified.
        let first = unsafe { *self.buffer.get_unchecked(pos) };
        if first < crate::codec::var_int::VAR_INT_U16_MARKER {
            self.position = pos + 1;
            let val = u64::from(first);
            if val > max {
                return Err(IoError::Format);
            }
            return Ok(val);
        }
        // SAFETY: `pos < self.buffer.len()`.
        let unread = unsafe { self.buffer.get_unchecked(pos..) };
        let Some((value, width)) = read_var_int_prefix(unread) else {
            self.position = pos + 1;
            return Err(IoError::Format);
        };
        self.position = pos + width;
        if value > max {
            return Err(IoError::Format);
        }
        Ok(value)
    }

    /// Reads a variable-length integer with no upper bound (alias for C# `ReadVarInt` without `max`).
    #[inline]
    pub fn read_var_uint(&mut self) -> IoResult<u64> {
        self.read_var_int(u64::MAX)
    }

    /// Reads a fixed-length string (C# `ReadFixedString`)
    #[inline]
    pub fn read_fixed_string(&mut self, length: usize) -> IoResult<String> {
        let slice = self.read_slice(length)?;
        let mut end = 0;
        while end < slice.len() && slice[end] != 0 {
            end += 1;
        }
        for &byte in &slice[end..] {
            if byte != 0 {
                return Err(IoError::Format);
            }
        }
        let text = str::from_utf8(&slice[..end]).map_err(|_| IoError::InvalidUtf8)?;
        Ok(text.to_string())
    }

    /// Reads a variable-length string (C# `ReadVarString`)
    #[inline]
    pub fn read_var_string(&mut self, max: usize) -> IoResult<String> {
        let length = usize::try_from(self.read_var_int(max as u64)?)
            .map_err(|_| IoError::invalid_data("Var-string length overflows usize"))?;
        let data = self.read_slice(length)?;
        let text = str::from_utf8(data).map_err(|_| IoError::InvalidUtf8)?;
        Ok(text.to_string())
    }

    /// Reads memory (C# `ReadMemory`)
    #[inline]
    pub fn read_memory(&mut self, count: usize) -> IoResult<&'a [u8]> {
        self.read_slice(count)
    }

    /// Reads variable-length memory (C# `ReadVarMemory`)
    #[inline]
    pub fn read_var_memory(&mut self, max: usize) -> IoResult<&'a [u8]> {
        let count = usize::try_from(self.read_var_int(max as u64)?)
            .map_err(|_| IoError::invalid_data("Var-memory length overflows usize"))?;
        self.read_slice(count)
    }

    /// Reads variable-length memory and returns an owned buffer (C# `ReadVarBytes`)
    #[inline]
    pub fn read_var_bytes(&mut self, max: usize) -> IoResult<Vec<u8>> {
        Ok(self.read_var_memory(max)?.to_vec())
    }

    /// Reads to end (C# `ReadToEnd`)
    #[inline]
    pub fn read_to_end(&mut self) -> IoResult<&'a [u8]> {
        let remaining = self.buffer.len().saturating_sub(self.position);
        self.read_slice(remaining)
    }
}

impl From<str::Utf8Error> for IoError {
    fn from(_: str::Utf8Error) -> Self {
        Self::InvalidUtf8
    }
}

impl IoError {
    /// Helper for creating `InvalidData` errors with a default context.
    pub fn invalid_data(message: impl Into<String>) -> Self {
        Self::InvalidData {
            context: "invalid data".to_string(),
            value: message.into(),
        }
    }

    /// Helper for creating `InvalidData` errors with explicit context/value pairs.
    pub fn invalid_data_with_context(context: impl Into<String>, value: impl Into<String>) -> Self {
        Self::InvalidData {
            context: context.into(),
            value: value.into(),
        }
    }
}
