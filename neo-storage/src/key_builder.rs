//! `KeyBuilder` - matches C# Neo.SmartContract.KeyBuilder exactly.
//!
//! This module provides a builder for constructing storage keys used by native contracts.

use crate::types::StorageKey;
use neo_primitives::{UInt160, UInt256};
use num_bigint::BigInt;
use smallvec::{SmallVec, smallvec};

/// Error type for `KeyBuilder` operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum KeyBuilderError {
    /// The `max_length` parameter was zero.
    #[error("max_length must be greater than zero")]
    InvalidMaxLength,
    /// The input data exceeds the maximum key length.
    #[error("Input data too large: current={current}, adding={adding}, max={max}")]
    DataTooLarge {
        /// Current key length.
        current: usize,
        /// Bytes being added.
        adding: usize,
        /// Maximum allowed length.
        max: usize,
    },
    /// Attempted to add a negative `BigInteger`.
    #[error("Cannot add negative BigInteger to key")]
    NegativeBigInteger,
}

/// Used to build storage keys for native contracts (matches C# `KeyBuilder`).
///
/// Inline-buffered up to `PREFIX_LENGTH + DEFAULT_MAX_LENGTH` (`69` bytes),
/// eliminating heap allocations for all standard Neo N3 contract keys.
#[derive(Debug)]
pub struct KeyBuilder {
    cache_data: SmallVec<[u8; Self::PREFIX_LENGTH + Self::DEFAULT_MAX_LENGTH]>,
    key_length: usize,
}

impl KeyBuilder {
    /// The prefix length (id + prefix byte).
    pub const PREFIX_LENGTH: usize = std::mem::size_of::<i32>() + std::mem::size_of::<u8>();

    /// Default maximum key size.
    pub const DEFAULT_MAX_LENGTH: usize = 64;

    /// Creates a builder with the exact payload capacity.
    ///
    /// This accepts zero payload bytes and is intended for compatibility
    /// adapters that must preserve legacy zero-capacity construction behavior.
    #[must_use]
    pub fn with_payload_capacity(id: i32, prefix: u8, payload_capacity: usize) -> Self {
        let total = payload_capacity
            .checked_add(Self::PREFIX_LENGTH)
            .expect("key payload_capacity overflow");
        let mut cache_data: SmallVec<[u8; Self::PREFIX_LENGTH + Self::DEFAULT_MAX_LENGTH]> =
            smallvec![0u8; total];
        cache_data[..4].copy_from_slice(&id.to_le_bytes());
        cache_data[4] = prefix;

        Self {
            cache_data,
            key_length: Self::PREFIX_LENGTH,
        }
    }

    /// Initializes a new instance.
    ///
    /// # Errors
    ///
    /// Returns `KeyBuilderError::InvalidMaxLength` if `max_length` is zero or overflows.
    pub fn try_new(id: i32, prefix: u8, max_length: usize) -> Result<Self, KeyBuilderError> {
        if max_length == 0 || max_length.checked_add(Self::PREFIX_LENGTH).is_none() {
            return Err(KeyBuilderError::InvalidMaxLength);
        }

        Ok(Self::with_payload_capacity(id, prefix, max_length))
    }

    /// Initializes a new instance (panics on invalid input).
    #[inline]
    #[must_use]
    pub fn new(id: i32, prefix: u8, max_length: usize) -> Self {
        Self::try_new(id, prefix, max_length).expect("max_length must be greater than zero")
    }

    /// Creates with default max length.
    #[inline]
    #[must_use]
    pub fn new_with_default(id: i32, prefix: u8) -> Self {
        Self::new(id, prefix, Self::DEFAULT_MAX_LENGTH)
    }

    #[inline]
    fn check_length(&self, length: usize) -> Result<(), KeyBuilderError> {
        if self
            .key_length
            .checked_add(length)
            .is_none_or(|total| total > self.cache_data.len())
        {
            return Err(KeyBuilderError::DataTooLarge {
                current: self.key_length,
                adding: length,
                max: self.cache_data.len(),
            });
        }
        Ok(())
    }

    /// Adds a byte to the key.
    pub fn try_add_byte(&mut self, key: u8) -> Result<&mut Self, KeyBuilderError> {
        self.check_length(1)?;
        self.cache_data[self.key_length] = key;
        self.key_length += 1;
        Ok(self)
    }

    /// Adds a byte to the key (panics on overflow).
    #[inline]
    pub fn add_byte(&mut self, key: u8) -> &mut Self {
        self.try_add_byte(key).expect("Input data too large")
    }

    /// Adds bytes to the key.
    pub fn try_add(&mut self, key: &[u8]) -> Result<&mut Self, KeyBuilderError> {
        self.check_length(key.len())?;
        self.cache_data[self.key_length..self.key_length + key.len()].copy_from_slice(key);
        self.key_length += key.len();
        Ok(self)
    }

    /// Adds bytes to the key (panics on overflow).
    #[inline]
    pub fn add(&mut self, key: &[u8]) -> &mut Self {
        self.try_add(key).expect("Input data too large")
    }

    /// Adds a `UInt160` to the key.
    #[inline]
    pub fn add_uint160(&mut self, key: &UInt160) -> &mut Self {
        self.add(key.as_byte_slice())
    }

    /// Adds a `UInt256` to the key.
    #[inline]
    pub fn add_uint256(&mut self, key: &UInt256) -> &mut Self {
        self.add(key.as_byte_slice())
    }

    /// Adds an i32 in big-endian format.
    #[inline]
    pub fn add_i32_be(&mut self, value: i32) -> &mut Self {
        self.add(&value.to_be_bytes())
    }

    /// Adds a u32 in big-endian format.
    #[inline]
    pub fn add_u32_be(&mut self, value: u32) -> &mut Self {
        self.add(&value.to_be_bytes())
    }

    /// Adds a `BigInteger` to the key.
    ///
    /// # Errors
    ///
    /// Returns `KeyBuilderError::NegativeBigInteger` if the value is negative.
    pub fn try_add_big_endian(&mut self, key: &BigInt) -> Result<&mut Self, KeyBuilderError> {
        let (sign, bytes) = key.to_bytes_be();
        if sign == num_bigint::Sign::Minus {
            return Err(KeyBuilderError::NegativeBigInteger);
        }
        self.try_add(&bytes)
    }

    /// Adds a `BigInteger` to the key (panics on error).
    #[inline]
    pub fn add_big_endian(&mut self, key: &BigInt) -> &mut Self {
        self.try_add_big_endian(key)
            .expect("Cannot add negative BigInteger to key")
    }

    /// Converts to `StorageKey`.
    #[inline]
    #[must_use]
    pub fn to_storage_key(&self) -> StorageKey {
        StorageKey::from_bytes(&self.cache_data[..self.key_length])
    }

    /// Gets the built key as a byte slice.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.cache_data[..self.key_length]
    }

    /// Gets the built key as bytes.
    #[inline]
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }

    /// Gets the current key length.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.key_length
    }

    /// Returns true if the key is empty (only has prefix).
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.key_length == Self::PREFIX_LENGTH
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_builder_new() {
        let builder = KeyBuilder::new(1, 0x01, 64);
        assert_eq!(builder.len(), KeyBuilder::PREFIX_LENGTH);
    }

    #[test]
    fn test_key_builder_try_new_zero_max_length() {
        let result = KeyBuilder::try_new(1, 0x01, 0);
        assert!(matches!(result, Err(KeyBuilderError::InvalidMaxLength)));
    }

    #[test]
    fn test_key_builder_add_byte() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        builder.add_byte(0x42);
        assert_eq!(builder.len(), KeyBuilder::PREFIX_LENGTH + 1);
    }

    #[test]
    fn test_key_builder_add_bytes() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        builder.add(&[0x01, 0x02, 0x03]);
        assert_eq!(builder.len(), KeyBuilder::PREFIX_LENGTH + 3);
    }

    #[test]
    fn test_key_builder_try_add_exceeds_max_length() {
        let mut builder = KeyBuilder::try_new(1, 0x01, 5).unwrap();
        let result = builder.try_add(&[0u8; 10]);
        assert!(matches!(result, Err(KeyBuilderError::DataTooLarge { .. })));
    }

    #[test]
    fn test_key_builder_to_bytes() {
        let mut builder = KeyBuilder::new(42, 0xAB, 64);
        builder.add_byte(0xFF);
        let bytes = builder.to_bytes();
        // id (4 bytes LE) + prefix (1 byte) + added byte
        assert_eq!(bytes.len(), 6);
        assert_eq!(&bytes[..4], &42i32.to_le_bytes());
        assert_eq!(bytes[4], 0xAB);
        assert_eq!(bytes[5], 0xFF);
    }

    #[test]
    fn test_key_builder_add_uint160() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        let hash = UInt160::zero();
        builder.add_uint160(&hash);
        assert_eq!(builder.len(), KeyBuilder::PREFIX_LENGTH + 20);
    }

    #[test]
    fn test_key_builder_add_uint256() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        let hash = UInt256::zero();
        builder.add_uint256(&hash);
        assert_eq!(builder.len(), KeyBuilder::PREFIX_LENGTH + 32);
    }

    #[test]
    fn test_key_builder_is_empty() {
        let builder = KeyBuilder::new_with_default(1, 0x01);
        assert!(builder.is_empty());

        let mut builder2 = KeyBuilder::new_with_default(1, 0x01);
        builder2.add_byte(0x00);
        assert!(!builder2.is_empty());
    }

    #[test]
    fn test_key_builder_error_display() {
        let err = KeyBuilderError::InvalidMaxLength;
        assert!(err.to_string().contains("greater than zero"));

        let err = KeyBuilderError::DataTooLarge {
            current: 10,
            adding: 20,
            max: 15,
        };
        assert!(err.to_string().contains("10"));
        assert!(err.to_string().contains("20"));
        assert!(err.to_string().contains("15"));
    }

    #[test]
    #[should_panic(expected = "max_length must be greater than zero")]
    fn test_key_builder_new_panics_on_zero() {
        let _ = KeyBuilder::new(1, 0x01, 0);
    }

    #[test]
    #[should_panic(expected = "Input data too large")]
    fn test_key_builder_add_panics_on_overflow() {
        let mut builder = KeyBuilder::new(1, 0x01, 5);
        builder.add(&[0u8; 10]);
    }

    #[test]
    #[should_panic(expected = "Input data too large")]
    fn test_key_builder_add_byte_panics_on_overflow() {
        let mut builder = KeyBuilder::new(1, 0x01, 1);
        builder.add_byte(0x01);
        builder.add_byte(0x02); // Should panic
    }

    #[test]
    fn test_key_builder_add_i32_be() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        builder.add_i32_be(0x12345678);
        let bytes = builder.to_bytes();
        // Check that the i32 is in big-endian format
        assert_eq!(&bytes[5..9], &0x12345678i32.to_be_bytes());
    }

    #[test]
    fn test_key_builder_add_u32_be() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        builder.add_u32_be(0xABCDEF00);
        let bytes = builder.to_bytes();
        // Check that the u32 is in big-endian format
        assert_eq!(&bytes[5..9], &0xABCDEF00u32.to_be_bytes());
    }

    #[test]
    fn test_key_builder_chaining() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        builder.add_byte(0x02).add_byte(0x03).add(&[0x04, 0x05]);
        assert_eq!(builder.len(), KeyBuilder::PREFIX_LENGTH + 4);
    }

    #[test]
    fn test_key_builder_try_add_byte_success() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        let result = builder.try_add_byte(0xFF);
        assert!(result.is_ok());
    }

    #[test]
    fn test_key_builder_try_add_success() {
        let mut builder = KeyBuilder::new_with_default(1, 0x01);
        let result = builder.try_add(&[0x01, 0x02, 0x03]);
        assert!(result.is_ok());
    }

    #[test]
    fn test_key_builder_exact_max_length() {
        let mut builder = KeyBuilder::try_new(1, 0x01, 3).unwrap();
        // Should be able to add exactly 3 bytes
        assert!(builder.try_add(&[0x01, 0x02, 0x03]).is_ok());
        // Adding one more should fail
        assert!(builder.try_add_byte(0x04).is_err());
    }

    #[test]
    fn test_key_builder_empty_key() {
        let builder = KeyBuilder::new_with_default(1, 0x01);
        let bytes = builder.to_bytes();
        // Should only contain prefix (4 bytes id + 1 byte prefix)
        assert_eq!(bytes.len(), KeyBuilder::PREFIX_LENGTH);
    }

    #[test]
    fn test_key_builder_negative_id() {
        let builder = KeyBuilder::new(-100, 0xFF, 10);
        let bytes = builder.to_bytes();
        assert_eq!(&bytes[..4], &(-100i32).to_le_bytes());
        assert_eq!(bytes[4], 0xFF);
    }

    #[test]
    fn test_key_builder_zero_id() {
        let builder = KeyBuilder::new(0, 0x00, 10);
        let bytes = builder.to_bytes();
        assert_eq!(&bytes[..4], &0i32.to_le_bytes());
        assert_eq!(bytes[4], 0x00);
    }

    #[test]
    fn test_key_builder_max_id() {
        let builder = KeyBuilder::new(i32::MAX, 0xFF, 10);
        let bytes = builder.to_bytes();
        assert_eq!(&bytes[..4], &i32::MAX.to_le_bytes());
    }

    #[test]
    fn test_key_builder_min_id() {
        let builder = KeyBuilder::new(i32::MIN, 0x00, 10);
        let bytes = builder.to_bytes();
        assert_eq!(&bytes[..4], &i32::MIN.to_le_bytes());
    }

    #[test]
    fn test_key_builder_to_storage_key() {
        let mut builder = KeyBuilder::new(42, 0xAB, 10);
        builder.add_byte(0xCD);
        let storage_key = builder.to_storage_key();

        // StorageKey::from_bytes correctly parses the byte array:
        // - First 4 bytes = id (42 in little-endian)
        // - Remaining bytes = key suffix (prefix 0xAB + data 0xCD)
        assert_eq!(storage_key.id(), 42);
        assert_eq!(storage_key.key(), &[0xAB, 0xCD]);

        // to_array() should reconstruct the original bytes
        let reconstructed = storage_key.to_array();
        let original_bytes = builder.to_bytes();
        assert_eq!(reconstructed, original_bytes);
    }

    #[test]
    fn test_key_builder_error_clone() {
        let err1 = KeyBuilderError::InvalidMaxLength;
        let err2 = err1.clone();
        assert_eq!(err1, err2);
    }

    #[test]
    fn test_key_builder_error_debug() {
        let err = KeyBuilderError::InvalidMaxLength;
        let debug_str = format!("{err:?}");
        assert!(debug_str.contains("InvalidMaxLength"));
    }

    #[test]
    fn test_key_builder_error_equality() {
        let err1 = KeyBuilderError::InvalidMaxLength;
        let err2 = KeyBuilderError::InvalidMaxLength;
        let err3 = KeyBuilderError::DataTooLarge {
            current: 1,
            adding: 2,
            max: 3,
        };

        assert_eq!(err1, err2);
        assert_ne!(err1, err3);
    }

    #[test]
    fn test_key_builder_prefix_length_constant() {
        assert_eq!(KeyBuilder::PREFIX_LENGTH, 5);
    }

    #[test]
    fn test_key_builder_default_max_length_constant() {
        assert_eq!(KeyBuilder::DEFAULT_MAX_LENGTH, 64);
    }
}
