//! StorageItem extension helpers for contract execution.
//!
//! The canonical `StorageItem` definition lives in `neo-storage` and stores
//! values inline up to 32 bytes without an extra boxed `CacheProvider` slot.

use neo_primitives::codec::serializable::helper::get_var_size_bytes;
use neo_primitives::codec::{IoResult, MemoryReader};
use num_bigint::BigInt;

// Re-export the canonical StorageItem from neo-storage.
pub use neo_storage::StorageItem;

/// Extension methods on [`StorageItem`] for integer and serialization helpers.
pub trait StorageItemExt {
    /// Initializes a storage item directly from a little-endian signed `BigInt`.
    fn from_bigint(value: BigInt) -> Self;

    /// Increases the stored integer value by the specified amount.
    fn add_ext(&mut self, integer: BigInt);

    /// Sets the stored integer value directly as little-endian signed bytes.
    fn set_bigint(&mut self, integer: BigInt);

    /// Decodes the stored bytes as a little-endian signed `BigInt`.
    fn to_bigint(&self) -> BigInt;

    /// Returns the encoded size (var-size prefix + payload).
    fn serialized_size(&self) -> usize;

    /// Deserialize from a memory reader (matches the C# signature).
    fn deserialize_reader(&mut self, reader: &mut MemoryReader<'_>) -> IoResult<()>;
}

impl StorageItemExt for StorageItem {
    fn from_bigint(value: BigInt) -> Self {
        Self::from_bytes(value.to_signed_bytes_le())
    }

    fn add_ext(&mut self, integer: BigInt) {
        let current = self.to_bigint();
        self.set_bigint(current + integer);
    }

    fn set_bigint(&mut self, integer: BigInt) {
        self.set_value(integer.to_signed_bytes_le());
    }

    fn to_bigint(&self) -> BigInt {
        let bytes = self.value();
        if bytes.is_empty() {
            return BigInt::ZERO;
        }
        BigInt::from_signed_bytes_le(bytes)
    }

    fn serialized_size(&self) -> usize {
        get_var_size_bytes(self.value())
    }

    fn deserialize_reader(&mut self, reader: &mut MemoryReader<'_>) -> IoResult<()> {
        let data = reader.read_to_end()?.to_vec();
        self.deserialize_from_bytes(&data);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigInt;

    #[test]
    fn from_bigint_stores_inline_bytes() {
        let value = BigInt::from(42);
        let item = StorageItem::from_bigint(value.clone());
        assert_eq!(item.to_bigint(), value);
        assert_eq!(item.value(), &[42]);
    }

    #[test]
    fn to_bigint_returns_zero_for_empty_item() {
        let item = StorageItem::new();
        assert_eq!(item.to_bigint(), BigInt::ZERO);
    }

    #[test]
    fn to_bigint_decodes_from_bytes() {
        let mut item = StorageItem::new();
        let value = BigInt::from(12345);
        item.deserialize_from_bytes(&value.to_signed_bytes_le());
        assert_eq!(item.to_bigint(), value);
    }

    #[test]
    fn set_bigint_replaces_stored_bytes() {
        let mut item = StorageItem::new();
        item.deserialize_from_bytes(&[1, 2, 3]);

        let new_value = BigInt::from(999);
        item.set_bigint(new_value.clone());
        assert_eq!(item.to_bigint(), new_value);
        assert_eq!(item.value(), new_value.to_signed_bytes_le().as_slice());
    }

    #[test]
    fn add_ext_increments_and_decrements_bigint_value() {
        let mut item = StorageItem::from_bigint(BigInt::from(10));
        item.add_ext(BigInt::from(5));
        assert_eq!(item.to_bigint(), BigInt::from(15));
        item.add_ext(BigInt::from(-18));
        assert_eq!(item.to_bigint(), BigInt::from(-3));
    }

    #[test]
    fn serialized_size_returns_correct_var_size() {
        let mut item = StorageItem::new();
        item.deserialize_from_bytes(&[1, 2, 3]);
        assert_eq!(item.serialized_size(), 4);
        assert_eq!(StorageItem::new().serialized_size(), 1);
    }

    #[test]
    fn deserialize_reader_loads_bytes_into_item() {
        let data = vec![1, 2, 3, 4, 5];
        let mut reader = MemoryReader::new(&data);
        let mut item = StorageItem::new();

        item.deserialize_reader(&mut reader).expect("deserialize");
        assert_eq!(item.value(), data.as_slice());
    }

    #[test]
    fn large_bigint_roundtrip() {
        let large_value = BigInt::from(i64::MAX) + BigInt::from(1000);
        let mut item = StorageItem::from_bigint(large_value.clone());
        item.add_ext(BigInt::from(100));
        assert_eq!(item.to_bigint(), large_value + BigInt::from(100));
    }
}
