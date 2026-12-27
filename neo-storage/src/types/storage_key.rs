use crate::hash_utils::{default_xx_hash3_seed, hash_code_combine_i32, xx_hash3_32};
use neo_primitives::{UInt160, UInt256};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smallvec::SmallVec;
use std::fmt;

/// Storage key for Neo blockchain.
///
/// Represents the keys in contract storage, matching C# Neo.SmartContract.StorageKey exactly.
/// Combines a contract ID with a key suffix to form a unique storage key.
///
/// Suffixes up to 36 bytes (`UInt160`, `UInt256`, MPT node hashes) are stored inline
/// without heap allocation.
#[derive(Clone, Debug)]
pub struct StorageKey {
    /// Contract ID (native contracts use negative IDs).
    pub id: i32,
    /// Key suffix (inline up to 36 bytes).
    key: SmallVec<[u8; 36]>,
    /// True only when constructed from raw bytes shorter than 4 bytes (`from_bytes` / `From<Vec<u8>>`).
    is_short_raw: bool,
}

impl Serialize for StorageKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct StorageKeySer<'a> {
            id: i32,
            key: &'a [u8],
        }
        StorageKeySer {
            id: self.id,
            key: &self.key,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StorageKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct StorageKeyDe {
            id: i32,
            key: Vec<u8>,
        }
        let raw = StorageKeyDe::deserialize(deserializer)?;
        Ok(Self::new(raw.id, raw.key))
    }
}

impl PartialEq for StorageKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.is_short_raw == other.is_short_raw
            && self.id == other.id
            && self.key.as_slice() == other.key.as_slice()
    }
}

impl Eq for StorageKey {}

impl std::hash::Hash for StorageKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.is_short_raw.hash(state);
        self.id.hash(state);
        self.key.as_slice().hash(state);
    }
}

impl StorageKey {
    /// Prefix length: sizeof(i32) + sizeof(u8) = 5 bytes.
    pub const PREFIX_LENGTH: usize = std::mem::size_of::<i32>() + std::mem::size_of::<u8>();

    /// Creates a new storage key.
    #[must_use]
    #[inline]
    pub fn new(id: i32, key: Vec<u8>) -> Self {
        Self {
            id,
            key: SmallVec::from_vec(key),
            is_short_raw: false,
        }
    }

    /// Creates a new storage key by copying `key` (inline for `<= 36` bytes).
    #[must_use]
    #[inline]
    pub fn from_slice(id: i32, key: &[u8]) -> Self {
        Self {
            id,
            key: SmallVec::from_slice(key),
            is_short_raw: false,
        }
    }

    /// Builds a key from `id`, `prefix`, and `suffix` directly in inline storage.
    #[must_use]
    #[inline]
    pub fn from_prefix_and_suffix(id: i32, prefix: u8, suffix: &[u8]) -> Self {
        let mut key = SmallVec::with_capacity(1 + suffix.len());
        key.push(prefix);
        key.extend_from_slice(suffix);
        Self {
            id,
            key,
            is_short_raw: false,
        }
    }

    /// Returns the total length of the serialized key.
    #[must_use]
    #[inline]
    pub fn length(&self) -> usize {
        if self.is_short_raw {
            self.key.len()
        } else {
            std::mem::size_of::<i32>() + self.key.len()
        }
    }

    /// Creates a storage key with a single-byte prefix.
    #[must_use]
    #[inline]
    pub fn create(id: i32, prefix: u8) -> Self {
        Self::from_prefix_and_suffix(id, prefix, &[])
    }

    /// Creates a storage key with prefix and single byte content.
    #[must_use]
    #[inline]
    pub fn create_with_byte(id: i32, prefix: u8, content: u8) -> Self {
        Self::from_prefix_and_suffix(id, prefix, &[content])
    }

    /// Creates a storage key with prefix and `UInt160` hash.
    #[must_use]
    #[inline]
    pub fn create_with_uint160(id: i32, prefix: u8, hash: &UInt160) -> Self {
        Self::from_prefix_and_suffix(id, prefix, &hash.as_bytes())
    }

    /// Creates a storage key with prefix and `UInt256` hash.
    #[must_use]
    #[inline]
    pub fn create_with_uint256(id: i32, prefix: u8, hash: &UInt256) -> Self {
        Self::from_prefix_and_suffix(id, prefix, &hash.as_bytes())
    }

    /// Creates a storage key with prefix, `UInt256` hash, and `UInt160` signer.
    #[must_use]
    #[inline]
    pub fn create_with_uint256_uint160(
        id: i32,
        prefix: u8,
        hash: &UInt256,
        signer: &UInt160,
    ) -> Self {
        let mut key = SmallVec::with_capacity(1 + 32 + 20);
        key.push(prefix);
        key.extend_from_slice(&hash.as_bytes());
        key.extend_from_slice(&signer.as_bytes());
        Self {
            id,
            key,
            is_short_raw: false,
        }
    }

    /// Creates a storage key with prefix and i32 value (big endian).
    #[must_use]
    #[inline]
    pub fn create_with_int32(id: i32, prefix: u8, big_endian: i32) -> Self {
        Self::from_prefix_and_suffix(id, prefix, &big_endian.to_be_bytes())
    }

    /// Creates a storage key with prefix and u32 value (big endian).
    #[must_use]
    #[inline]
    pub fn create_with_uint32(id: i32, prefix: u8, big_endian: u32) -> Self {
        Self::from_prefix_and_suffix(id, prefix, &big_endian.to_be_bytes())
    }

    /// Creates a storage key with prefix and i64 value (big endian).
    #[must_use]
    #[inline]
    pub fn create_with_int64(id: i32, prefix: u8, big_endian: i64) -> Self {
        Self::from_prefix_and_suffix(id, prefix, &big_endian.to_be_bytes())
    }

    /// Creates a storage key with prefix and u64 value (big endian).
    #[must_use]
    #[inline]
    pub fn create_with_uint64(id: i32, prefix: u8, big_endian: u64) -> Self {
        Self::from_prefix_and_suffix(id, prefix, &big_endian.to_be_bytes())
    }

    /// Creates a storage key with prefix and byte content.
    #[must_use]
    #[inline]
    pub fn create_with_bytes(id: i32, prefix: u8, content: &[u8]) -> Self {
        Self::from_prefix_and_suffix(id, prefix, content)
    }

    /// Creates a search prefix for iterating contract storage.
    #[must_use]
    pub fn create_search_prefix(id: i32, prefix: &[u8]) -> Vec<u8> {
        let mut buffer = vec![0u8; std::mem::size_of::<i32>() + prefix.len()];
        buffer[..4].copy_from_slice(&id.to_le_bytes());
        buffer[4..].copy_from_slice(prefix);
        buffer
    }

    /// Returns the contract ID.
    #[must_use]
    #[inline]
    pub const fn id(&self) -> i32 {
        self.id
    }

    #[must_use]
    #[inline]
    pub(crate) const fn is_short_raw(&self) -> bool {
        self.is_short_raw
    }

    /// Returns the key suffix.
    #[must_use]
    #[inline]
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// Alias for `key()` - returns the suffix portion (excluding contract ID).
    #[must_use]
    #[inline]
    pub fn suffix(&self) -> &[u8] {
        &self.key
    }

    /// Returns the full key bytes as a slice (zero-copy for short raw keys).
    ///
    /// Callers that only need to read the bytes without an owned `Vec` should
    /// prefer [`Self::with_serialized_bytes`].
    #[must_use]
    pub fn as_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        if self.is_short_raw {
            std::borrow::Cow::Borrowed(&self.key)
        } else {
            std::borrow::Cow::Owned(self.build())
        }
    }

    /// Passes the full serialized key bytes (`contract_id_le || suffix`) to `f`
    /// without heap allocation when the key fits in 128 bytes.
    #[inline]
    pub fn with_serialized_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        if self.is_short_raw {
            return f(&self.key);
        }
        let total_len = std::mem::size_of::<i32>() + self.key.len();
        if total_len <= 128 {
            let mut stack_buf = [0u8; 128];
            stack_buf[..4].copy_from_slice(&self.id.to_le_bytes());
            stack_buf[4..total_len].copy_from_slice(&self.key);
            f(&stack_buf[..total_len])
        } else {
            let owned = self.build();
            f(&owned)
        }
    }

    /// Converts the storage key to an owned byte array for storage.
    #[must_use]
    pub fn to_array(&self) -> Vec<u8> {
        if self.is_short_raw {
            self.key.to_vec()
        } else {
            self.build()
        }
    }

    /// Returns the hash code using the same algorithm as the C# implementation.
    #[must_use]
    pub fn hash_code(&self) -> i32 {
        let seed = default_xx_hash3_seed();
        let suffix_hash = xx_hash3_32(&self.key, seed);
        hash_code_combine_i32(self.id, suffix_hash)
    }

    /// Builds the full key bytes.
    fn build(&self) -> Vec<u8> {
        let mut buffer = vec![0u8; std::mem::size_of::<i32>() + self.key.len()];
        buffer[..4].copy_from_slice(&self.id.to_le_bytes());
        buffer[4..].copy_from_slice(&self.key);
        buffer
    }

    /// Creates a storage key from raw bytes.
    #[must_use]
    #[inline]
    pub fn from_bytes(raw: &[u8]) -> Self {
        if raw.len() < 4 {
            return Self {
                id: 0,
                key: SmallVec::from_slice(raw),
                is_short_raw: true,
            };
        }
        let id = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        Self {
            id,
            key: SmallVec::from_slice(&raw[4..]),
            is_short_raw: false,
        }
    }

    /// Determines whether the serialized key bytes start with the given prefix.
    ///
    /// Mirrors C# v3.11.2 `StorageKey.StartsWith(ReadOnlySpan<byte>)`.
    #[must_use]
    pub fn starts_with_serialized(&self, prefix: &[u8]) -> bool {
        if self.is_short_raw {
            return self.key.starts_with(prefix);
        }
        let id_bytes = self.id.to_le_bytes();
        if prefix.len() <= id_bytes.len() {
            id_bytes.starts_with(prefix)
        } else {
            prefix[..4] == id_bytes && self.key.starts_with(&prefix[4..])
        }
    }

    /// Determines whether the serialized key bytes equal the given bytes.
    ///
    /// Mirrors C# v3.11.2 `StorageKey.SequenceEqual(ReadOnlySpan<byte>)`.
    #[must_use]
    pub fn serialized_equals(&self, other: &[u8]) -> bool {
        if self.is_short_raw {
            return self.key.as_slice() == other;
        }
        other.len() == 4 + self.key.len()
            && other[..4] == self.id.to_le_bytes()
            && other[4..] == self.key[..]
    }

    /// Compares two keys in serialized byte order (C# `StorageKeyComparer`).
    ///
    /// The default [`Ord`] implementation orders numerically by contract id,
    /// which matches persistence semantics but diverges from the on-disk byte
    /// order for negative ids: id `-5` serializes as `FB FF FF FF`, which
    /// sorts after id `10` (`0A 00 00 00`). Scans that are not bounded by a
    /// single contract id must use this comparison to match C# seek order.
    #[must_use]
    pub fn compare_serialized(&self, other: &StorageKey) -> std::cmp::Ordering {
        if !self.is_short_raw && !other.is_short_raw {
            return self
                .id
                .to_le_bytes()
                .cmp(&other.id.to_le_bytes())
                .then_with(|| self.key.as_slice().cmp(other.key.as_slice()));
        }
        self.with_serialized_bytes(|lhs| other.with_serialized_bytes(|rhs| lhs.cmp(rhs)))
    }

    /// Compares the serialized key against raw bytes in byte order.
    ///
    /// Mirrors the second operand of C#
    /// `StorageKey.Compare(StorageKey, IComparer, StorageKey)` being a raw
    /// serialized buffer (e.g. a range end in `FindRange`).
    #[must_use]
    pub fn compare_serialized_bytes(&self, other: &[u8]) -> std::cmp::Ordering {
        if self.is_short_raw {
            return self.key.as_slice().cmp(other);
        }
        if other.len() >= 4 {
            return self
                .id
                .to_le_bytes()
                .as_slice()
                .cmp(&other[..4])
                .then_with(|| self.key.as_slice().cmp(&other[4..]));
        }
        self.with_serialized_bytes(|bytes| bytes.cmp(other))
    }
}

impl PartialOrd for StorageKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StorageKey {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match self.id.cmp(&other.id) {
            // A raw key shorter than the contract id may have the same suffix
            // as a contract-zero key. Ordered maps must distinguish them like Eq.
            std::cmp::Ordering::Equal => self
                .key
                .as_slice()
                .cmp(other.key.as_slice())
                .then_with(|| self.is_short_raw.cmp(&other.is_short_raw)),
            other => other,
        }
    }
}

impl From<Vec<u8>> for StorageKey {
    #[inline]
    fn from(value: Vec<u8>) -> Self {
        Self::from_bytes(&value)
    }
}

impl From<&[u8]> for StorageKey {
    fn from(value: &[u8]) -> Self {
        Self::from_bytes(value)
    }
}

impl fmt::Display for StorageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.key.is_empty() {
            write!(f, "Id = {}, Key = {{}}", self.id)
        } else {
            write!(
                f,
                "Id = {}, Prefix = 0x{:02x}, Key = {{ {} }}",
                self.id,
                self.key[0],
                self.key[1..]
                    .iter()
                    .map(|b| format!("0x{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_storage_key_creation() {
        let key = StorageKey::new(-1, vec![0x01, 0x02, 0x03]);
        assert_eq!(key.id(), -1);
        assert_eq!(key.key(), &[0x01, 0x02, 0x03]);
    }

    #[test]
    fn test_storage_key_create() {
        let key = StorageKey::create(-4, 0x05);
        assert_eq!(key.id(), -4);
        assert_eq!(key.key(), &[0x05]);
    }

    #[test]
    fn test_storage_key_create_with_byte() {
        let key = StorageKey::create_with_byte(-1, 0x10, 0x42);
        assert_eq!(key.id(), -1);
        assert_eq!(key.key(), &[0x10, 0x42]);
    }

    #[test]
    fn test_storage_key_create_with_uint160() {
        let hash = UInt160::zero();
        let key = StorageKey::create_with_uint160(-1, 0x14, &hash);
        assert_eq!(key.id(), -1);
        assert_eq!(key.key().len(), 21);
        assert_eq!(key.key()[0], 0x14);
    }

    #[test]
    fn test_storage_key_create_with_uint256() {
        let hash = UInt256::zero();
        let key = StorageKey::create_with_uint256(-2, 0x15, &hash);
        assert_eq!(key.id(), -2);
        assert_eq!(key.key().len(), 33);
        assert_eq!(key.key()[0], 0x15);
    }

    #[test]
    fn test_storage_key_create_with_int32() {
        let key = StorageKey::create_with_int32(-1, 0x20, 0x12345678);
        assert_eq!(key.id(), -1);
        assert_eq!(key.key().len(), 5);
        assert_eq!(key.key()[0], 0x20);
        assert_eq!(&key.key()[1..], &[0x12, 0x34, 0x56, 0x78]);
    }

    #[test]
    fn test_storage_key_create_with_int64() {
        let key = StorageKey::create_with_int64(-1, 0x21, 0x123456789ABCDEF0u64 as i64);
        assert_eq!(key.id(), -1);
        assert_eq!(key.key().len(), 9);
        assert_eq!(key.key()[0], 0x21);
    }

    #[test]
    fn test_storage_key_create_with_bytes() {
        let content = vec![0xAA, 0xBB, 0xCC];
        let key = StorageKey::create_with_bytes(-1, 0x30, &content);
        assert_eq!(key.id(), -1);
        assert_eq!(key.key(), &[0x30, 0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn test_storage_key_create_search_prefix() {
        let prefix = StorageKey::create_search_prefix(-1, &[0x14]);
        assert_eq!(prefix.len(), 5);
        assert_eq!(&prefix[..4], &(-1i32).to_le_bytes());
        assert_eq!(prefix[4], 0x14);
    }

    #[test]
    fn test_storage_key_ordering() {
        let key1 = StorageKey::new(-1, vec![0x01]);
        let key2 = StorageKey::new(-1, vec![0x02]);
        let key3 = StorageKey::new(0, vec![0x01]);

        assert!(key1 < key2);
        assert!(key1 < key3);
    }

    #[test]
    fn test_storage_key_ordering_same_id() {
        let key1 = StorageKey::new(5, vec![0x01]);
        let key2 = StorageKey::new(5, vec![0x02]);
        let key3 = StorageKey::new(5, vec![0x01]);

        assert!(key1 < key2);
        assert_eq!(key1, key3);
        assert!(key2 > key1);
    }

    #[test]
    fn test_storage_key_ordering_different_id() {
        let key1 = StorageKey::new(-5, vec![0xFF]);
        let key2 = StorageKey::new(10, vec![0x00]);

        assert!(key1 < key2);
    }

    #[test]
    fn test_storage_key_to_array() {
        let key = StorageKey::new(-1, vec![0xAA, 0xBB]);
        let array = key.to_array();
        assert_eq!(&array[..4], &(-1i32).to_le_bytes());
        assert_eq!(&array[4..], &[0xAA, 0xBB]);
    }

    #[test]
    fn test_storage_key_from_bytes() {
        let bytes = vec![0x01, 0x02, 0x03, 0x04, 0xAA, 0xBB];
        let key = StorageKey::from_bytes(&bytes);
        let expected_id = i32::from_le_bytes([0x01, 0x02, 0x03, 0x04]);
        assert_eq!(key.id(), expected_id);
        assert_eq!(key.key(), &[0xAA, 0xBB]);
    }

    #[test]
    fn test_storage_key_equality_and_hash_ignore_cached_bytes() {
        use std::collections::HashSet;

        let constructed = StorageKey::new(-1, vec![0xAA, 0xBB]);
        let roundtrip = StorageKey::from_bytes(&constructed.to_array());

        assert_eq!(constructed, roundtrip);

        let mut keys = HashSet::new();
        keys.insert(constructed);
        assert!(keys.contains(&roundtrip));
    }

    #[test]
    fn test_storage_key_suffix() {
        let key = StorageKey::new(-1, vec![0x01, 0x02]);
        assert_eq!(key.suffix(), key.key());
    }

    #[test]
    fn test_storage_key_length() {
        let key = StorageKey::new(-1, vec![0x01, 0x02, 0x03]);
        assert_eq!(key.length(), 7);
        assert_eq!(key.length(), key.to_array().len());
        let roundtrip = StorageKey::from_bytes(&key.to_array());
        assert_eq!(roundtrip.length(), 7);
    }

    #[test]
    fn test_storage_key_clone() {
        let key1 = StorageKey::new(-1, vec![0x01, 0x02]);
        let key2 = key1.clone();
        assert_eq!(key1, key2);
    }

    #[test]
    fn test_storage_key_hash_set() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        let key1 = StorageKey::new(-1, vec![0x01]);
        let key2 = StorageKey::new(-1, vec![0x01]);
        let key3 = StorageKey::new(-1, vec![0x02]);

        set.insert(key1.clone());
        assert!(set.contains(&key2));
        assert!(!set.contains(&key3));
    }

    #[test]
    fn test_storage_key_get_hash_code() {
        let key = StorageKey::new(-1, vec![0x14, 0xAA, 0xBB]);
        let hash1 = key.hash_code();
        let hash2 = key.hash_code();
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_storage_key_display_empty() {
        let key = StorageKey::new(-1, vec![]);
        let display = format!("{key}");
        assert!(display.contains("Id = -1"));
        assert!(display.contains("Key = {}"));
    }

    #[test]
    fn test_storage_key_display_with_prefix() {
        let key = StorageKey::new(-1, vec![0x14, 0xAA, 0xBB]);
        let display = format!("{key}");
        assert!(display.contains("Id = -1"));
        assert!(display.contains("Prefix = 0x14"));
    }

    #[test]
    fn test_storage_key_debug() {
        let key = StorageKey::new(-1, vec![0x01]);
        let debug_str = format!("{key:?}");
        assert!(debug_str.contains("StorageKey"));
    }

    #[test]
    fn test_storage_key_from_vec() {
        let bytes = vec![0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x02];
        let key: StorageKey = bytes.into();
        assert_eq!(key.id(), -1);
        assert_eq!(key.key(), &[0x01, 0x02]);
    }

    #[test]
    fn test_storage_key_from_slice() {
        let bytes: &[u8] = &[0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x02];
        let key: StorageKey = bytes.into();
        assert_eq!(key.id(), -1);
        assert_eq!(key.key(), &[0x01, 0x02]);
    }

    #[test]
    fn test_serde_storage_key() {
        let key = StorageKey::new(-1, vec![0x01, 0x02]);
        let serialized = serde_json::to_string(&key).unwrap();
        let deserialized: StorageKey = serde_json::from_str(&serialized).unwrap();
        assert_eq!(key.id, deserialized.id);
        assert_eq!(key.key, deserialized.key);
    }

    #[test]
    fn test_storage_key_serialized_prefix_and_equality() {
        let key = StorageKey::new(-1, vec![0x14, 0xAA]);
        let bytes = key.to_array();

        assert!(key.starts_with_serialized(&bytes[..2]));
        assert!(key.starts_with_serialized(&bytes));
        assert!(!key.starts_with_serialized(&[0x01, 0x02]));
        assert!(key.serialized_equals(&bytes));
        // id -2 (FF FF FF FE) differs from id -1 (FF FF FF FF).
        assert!(!key.serialized_equals(&[0xFF, 0xFF, 0xFF, 0xFE, 0x14, 0xAA]));

        // Cached and uncached representations must agree.
        let cached = StorageKey::from_bytes(&bytes);
        assert!(cached.starts_with_serialized(&bytes[..2]));
        assert!(cached.serialized_equals(&bytes));
    }

    #[test]
    fn test_storage_key_compare_serialized_byte_order() {
        // Byte order compares the serialized LE id, so id -5 (FB FF FF FF)
        // sorts AFTER id 10 (0A 00 00 00) even though it is numerically
        // smaller. This matches the C# StorageKeyComparer seek order.
        let negative = StorageKey::new(-5, vec![0xFF]);
        let positive = StorageKey::new(10, vec![0x00]);

        assert_eq!(negative.cmp(&positive), std::cmp::Ordering::Less);
        assert_eq!(
            negative.compare_serialized(&positive),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            positive.compare_serialized(&negative),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            positive.compare_serialized_bytes(&negative.as_bytes()),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            negative.compare_serialized(&negative),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn test_storage_key_compare_serialized_agrees_within_id() {
        // Within a single contract id the numeric and byte orders coincide.
        let low = StorageKey::new(3, vec![0x01, 0x00]);
        let high = StorageKey::new(3, vec![0x02, 0x7F]);

        assert_eq!(low.cmp(&high), low.compare_serialized(&high));
        assert_eq!(high.cmp(&low), high.compare_serialized(&low));
    }

    #[test]
    fn test_storage_key_with_serialized_bytes_matches_to_array() {
        let short = StorageKey::new(-4, vec![0x01, 0x02, 0x03]);
        short.with_serialized_bytes(|bytes| assert_eq!(bytes, short.to_array().as_slice()));

        let cached = StorageKey::from_bytes(&short.to_array());
        cached.with_serialized_bytes(|bytes| assert_eq!(bytes, cached.to_array().as_slice()));

        let boundary = StorageKey::new(7, vec![0xAA; 124]);
        boundary.with_serialized_bytes(|bytes| {
            assert_eq!(bytes.len(), 128);
            assert_eq!(bytes, boundary.to_array().as_slice());
        });

        let long = StorageKey::new(7, vec![0xBB; 125]);
        long.with_serialized_bytes(|bytes| {
            assert_eq!(bytes.len(), 129);
            assert_eq!(bytes, long.to_array().as_slice());
        });
    }

    #[test]
    fn test_storage_key_zero_alloc_comparisons_cover_boundaries() {
        let short_raw = vec![0x01, 0x02];
        let short_cached = StorageKey::from(short_raw.clone());
        let standard = StorageKey::new(-3, vec![0xAA; 160]);
        let standard_raw = standard.to_array();

        for prefix_len in 0..=8 {
            let prefix = &standard_raw[..prefix_len];
            assert_eq!(
                standard.starts_with_serialized(prefix),
                standard.as_bytes().starts_with(prefix)
            );
        }
        assert!(!standard.starts_with_serialized(&[0xAA; 200]));
        assert!(standard.serialized_equals(&standard_raw));
        assert!(!standard.serialized_equals(&standard_raw[..3]));
        assert_eq!(
            standard.compare_serialized_bytes(&short_raw),
            standard.as_bytes().as_ref().cmp(short_raw.as_slice())
        );
        assert_eq!(
            standard.compare_serialized(&short_cached),
            standard
                .as_bytes()
                .as_ref()
                .cmp(short_cached.as_bytes().as_ref())
        );
        assert_eq!(
            short_cached.compare_serialized(&standard),
            short_cached
                .as_bytes()
                .as_ref()
                .cmp(standard.as_bytes().as_ref())
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_storage_key_serialized_layout_and_equality() {
        let id: i32 = kani::any();
        let prefix: u8 = kani::any();
        let suffix: [u8; 4] = kani::any();
        let key = StorageKey::from_prefix_and_suffix(id, prefix, &suffix);
        assert_eq!(key.length(), 4 + 1 + 4);

        let mut expected = [0u8; 9];
        expected[..4].copy_from_slice(&id.to_le_bytes());
        expected[4] = prefix;
        expected[5..9].copy_from_slice(&suffix);

        key.with_serialized_bytes(|bytes| {
            assert_eq!(bytes, &expected);
        });
        assert!(key.serialized_equals(&expected));
        assert!(key.starts_with_serialized(&expected[..5]));
    }

    #[kani::proof]
    fn prove_storage_key_compare_serialized_matches_byte_order() {
        let id_a: i32 = kani::any();
        let id_b: i32 = kani::any();
        let p_a: u8 = kani::any();
        let p_b: u8 = kani::any();
        let a = StorageKey::create(id_a, p_a);
        let b = StorageKey::create(id_b, p_b);

        let mut raw_a = [0u8; 5];
        raw_a[..4].copy_from_slice(&id_a.to_le_bytes());
        raw_a[4] = p_a;
        let mut raw_b = [0u8; 5];
        raw_b[..4].copy_from_slice(&id_b.to_le_bytes());
        raw_b[4] = p_b;

        assert_eq!(a.compare_serialized(&b), raw_a.cmp(&raw_b));
        assert_eq!(b.compare_serialized(&a), raw_b.cmp(&raw_a));
        assert_eq!(a.compare_serialized(&a), std::cmp::Ordering::Equal);
    }
}
