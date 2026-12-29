//! Buffer stack item implementation for the Neo Virtual Machine.

use crate::StackItemType;
use crate::next_stack_item_id;
use crate::{VmError, VmResult};
use num_bigint::BigInt;
use parking_lot::Mutex;
use std::sync::Arc;

/// Represents a mutable byte buffer in the VM.
///
/// In C# Neo, Buffer uses reference equality (`ReferenceEquals`), meaning two Buffer
/// instances are only equal if they are the same instance. We achieve this in Rust
/// by assigning each Buffer a unique `id` at creation and comparing only the `id`.
#[derive(Debug, Clone)]
pub struct Buffer {
    inner: Arc<Mutex<BufferInner>>,
    id: usize,
}

#[derive(Debug)]
struct BufferInner {
    data: Vec<u8>,
}

impl PartialEq for Buffer {
    /// Compares Buffers by identity (id), matching C# `ReferenceEquals` semantics.
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl Eq for Buffer {}

impl Buffer {
    /// Creates a new buffer with the specified data.
    #[must_use]
    pub fn new(data: Vec<u8>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BufferInner { data })),
            id: next_stack_item_id(),
        }
    }

    /// Returns the identity assigned to this buffer.
    #[inline]
    #[must_use]
    pub const fn id(&self) -> usize {
        self.id
    }

    /// Gets the buffer data.
    #[must_use]
    pub fn data(&self) -> Vec<u8> {
        self.inner.lock().data.clone()
    }

    /// Provides zero-copy read access to the buffer data under the lock.
    #[inline]
    pub fn with_data<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let inner = self.inner.lock();
        f(&inner.data)
    }

    /// Gets a mutable reference to the buffer data.
    pub(crate) fn with_data_mut<R>(&self, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        let mut inner = self.inner.lock();
        f(&mut inner.data)
    }

    /// Returns a stable pointer to the underlying storage for identity tracking.
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.inner.lock().data.as_ptr()
    }

    /// Gets the type of the stack item.
    #[must_use]
    pub const fn stack_item_type(&self) -> StackItemType {
        StackItemType::Buffer
    }

    /// Gets the length of the buffer.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock().data.len()
    }

    /// Returns true if the buffer is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.lock().data.is_empty()
    }

    /// Gets the byte at the specified index.
    pub fn get(&self, index: usize) -> VmResult<u8> {
        let inner = self.inner.lock();
        inner
            .data
            .get(index)
            .copied()
            .ok_or_else(|| VmError::invalid_operation_msg(format!("Index out of range: {index}")))
    }

    /// Sets the byte at the specified index.
    pub fn set(&self, index: usize, value: u8) -> VmResult<()> {
        let mut inner = self.inner.lock();
        if index >= inner.data.len() {
            return Err(VmError::invalid_operation_msg(format!(
                "Index out of range: {index}"
            )));
        }

        inner.data[index] = value;
        Ok(())
    }

    /// Converts the buffer to an integer.
    pub fn to_integer(&self) -> VmResult<BigInt> {
        self.with_data(|data| {
            if data.is_empty() {
                return Ok(BigInt::from(0));
            }
            if data.len() > crate::semantics::numeric::MAX_INTEGER_SIZE {
                return Err(VmError::invalid_type_simple(
                    "Buffer exceeds maximum integer size",
                ));
            }
            // Matches C# `new BigInteger(byte[])`: signed little-endian two's complement.
            Ok(BigInt::from_signed_bytes_le(data))
        })
    }

    /// Converts the buffer to a boolean (always `true` for reference type `Buffer` in NeoVM).
    #[must_use]
    pub const fn to_boolean(&self) -> bool {
        true
    }

    /// Creates a deep copy of the buffer.
    #[must_use]
    pub fn deep_copy(&self) -> Self {
        Self::new(self.data())
    }

    /// Appends the given bytes to the buffer.
    pub fn extend_from_slice(&self, slice: &[u8]) {
        self.with_data_mut(|data| data.extend_from_slice(slice));
    }

    /// Consumes the buffer and returns the underlying bytes.
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        self.data()
    }
}

impl PartialOrd for Buffer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Buffer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let self_data = self.data();
        other.with_data(|other_data| self_data.as_slice().cmp(other_data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_to_boolean_and_to_integer_limits() {
        assert!(Buffer::new(vec![]).to_boolean());
        assert!(Buffer::new(vec![0, 0]).to_boolean());
        assert!(Buffer::new(vec![1; 32]).to_integer().is_ok());
        assert!(Buffer::new(vec![1; 33]).to_integer().is_err());
    }
}
