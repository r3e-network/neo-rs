use std::any::Any;
use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use neo_primitives::{StorageValue, StorageValueResult};
use serde::{Deserialize, Serialize};

/// Trait for opaque cache values stored in `StorageItem`.
///
/// This allows higher-level crates (e.g. neo-core) to store type-specific
/// caches (BigInteger, Interoperable) without neo-storage depending on
/// those types directly.
pub trait CacheProvider: Send + Sync + fmt::Debug {
    /// Serialize the cached value to bytes.
    fn to_bytes(&self) -> Vec<u8>;
    /// Clone into a new boxed trait object.
    fn clone_box(&self) -> Box<dyn CacheProvider>;
    /// Upcast to `&dyn Any` so callers can `downcast_ref` to a concrete type.
    fn as_any(&self) -> &dyn Any;
}

/// Maximum byte length stored inline in [`StorageItem`] without heap allocation.
///
/// Covers `UInt160` (20B), `UInt256` (32B), NEP-17/GAS/NEO balances, policy
/// scalars, and contract ID/update-counter pointers.
pub const STORAGE_BYTES_INLINE_CAP: usize = 32;

/// Compact copy-on-share byte storage for [`StorageItem`].
///
/// Invariant (enforced by constructors):
/// - `Inline`: `len <= STORAGE_BYTES_INLINE_CAP` (0 heap allocations).
/// - `Shared`: `len > STORAGE_BYTES_INLINE_CAP` (1 heap allocation via `Arc<[u8]>`).
/// - `Owned`: `len > STORAGE_BYTES_INLINE_CAP` (preserves zero-copy `Vec` moves
///   and unique-owner in-place tail growth for `TransactionState` patches).
#[derive(Clone)]
enum StorageBytes {
    Inline {
        len: u8,
        data: [u8; STORAGE_BYTES_INLINE_CAP],
    },
    Shared(Arc<[u8]>),
    Owned(Arc<Vec<u8>>),
}

impl StorageBytes {
    #[inline]
    const fn empty() -> Self {
        Self::Inline {
            len: 0,
            data: [0u8; STORAGE_BYTES_INLINE_CAP],
        }
    }

    #[inline]
    fn from_slice(bytes: &[u8]) -> Self {
        let len = bytes.len();
        if len <= STORAGE_BYTES_INLINE_CAP {
            let mut data = [0u8; STORAGE_BYTES_INLINE_CAP];
            data[..len].copy_from_slice(bytes);
            Self::Inline {
                len: len as u8,
                data,
            }
        } else {
            Self::Shared(Arc::from(bytes))
        }
    }

    #[inline]
    fn from_vec(bytes: Vec<u8>) -> Self {
        let len = bytes.len();
        if len <= STORAGE_BYTES_INLINE_CAP {
            let mut data = [0u8; STORAGE_BYTES_INLINE_CAP];
            data[..len].copy_from_slice(&bytes);
            Self::Inline {
                len: len as u8,
                data,
            }
        } else {
            Self::Owned(Arc::new(bytes))
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, data } => &data[..usize::from(*len)],
            Self::Shared(arc) => arc.as_ref(),
            Self::Owned(arc) => arc.as_slice(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => usize::from(*len),
            Self::Shared(arc) => arc.len(),
            Self::Owned(arc) => arc.len(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Inline { len, data } => data[..usize::from(len)].to_vec(),
            Self::Shared(arc) => arc.to_vec(),
            Self::Owned(arc) => Arc::try_unwrap(arc).unwrap_or_else(|arc| (*arc).clone()),
        }
    }

    #[inline]
    fn try_vec_mut(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Self::Owned(arc) => Arc::get_mut(arc),
            Self::Inline { .. } | Self::Shared(_) => None,
        }
    }
}

impl PartialEq for StorageBytes {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for StorageBytes {}

impl fmt::Debug for StorageBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}

/// Storage item for Neo blockchain.
///
/// Represents a value stored in the contract storage, optionally backed by
/// a typed cache (BigInteger / Interoperable) and a constant flag.
#[derive(Serialize, Deserialize)]
pub struct StorageItem {
    /// The stored value bytes: inline up to 32 bytes (0 heap allocations) or
    /// reference-counted for larger buffers so cache hits clone in O(1).
    #[serde(
        serialize_with = "serialize_shared_bytes",
        deserialize_with = "deserialize_shared_bytes"
    )]
    value: StorageBytes,
    /// Whether this item is constant (cannot be modified).
    is_constant: bool,
    /// Optional typed cache for lazy materialisation.
    #[serde(skip)]
    cache: Option<Box<dyn CacheProvider>>,
}

fn serialize_shared_bytes<S>(value: &StorageBytes, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    value.as_slice().serialize(serializer)
}

fn deserialize_shared_bytes<'de, D>(deserializer: D) -> Result<StorageBytes, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<u8>::deserialize(deserializer).map(StorageBytes::from_vec)
}

impl StorageItem {
    /// Creates a new empty storage item.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            value: StorageBytes::empty(),
            is_constant: false,
            cache: None,
        }
    }

    /// Creates a storage item from bytes (inline for `<= 32` bytes).
    #[must_use]
    pub fn from_bytes(value: Vec<u8>) -> Self {
        Self {
            value: StorageBytes::from_vec(value),
            is_constant: false,
            cache: None,
        }
    }

    /// Creates a storage item from a borrowed slice (0 heap allocations for
    /// `<= 32` bytes, single `Arc<[u8]>` allocation for larger buffers).
    #[must_use]
    #[inline]
    pub fn from_slice(value: &[u8]) -> Self {
        Self {
            value: StorageBytes::from_slice(value),
            is_constant: false,
            cache: None,
        }
    }

    /// Creates a constant storage item.
    #[must_use]
    pub fn constant(value: Vec<u8>) -> Self {
        Self {
            value: StorageBytes::from_vec(value),
            is_constant: true,
            cache: None,
        }
    }

    /// Returns a clone of the stored value, converting from cache when the
    /// raw bytes are empty but a cache is present.
    #[must_use]
    pub fn to_value(&self) -> Vec<u8> {
        if !self.value.is_empty() || self.cache.is_none() {
            return self.value.as_slice().to_vec();
        }
        self.cache.as_ref().unwrap().to_bytes()
    }

    /// Returns a reference to the raw stored bytes (may be empty even when a
    /// cache is populated).
    #[must_use]
    #[inline]
    pub fn value(&self) -> &[u8] {
        self.value.as_slice()
    }

    /// Returns a zero-copy slice when no lazy cache materialization is needed.
    #[inline]
    #[must_use]
    pub fn borrowed_value(&self) -> Option<&[u8]> {
        if !self.value.is_empty() || self.cache.is_none() {
            Some(self.value.as_slice())
        } else {
            None
        }
    }

    /// Returns a cloned shared `Arc<[u8]>` handle when this item holds an
    /// immutable >32B shared buffer (allowing zero-copy handoff to `VmBytes`).
    #[inline]
    #[must_use]
    pub fn as_shared_arc(&self) -> Option<Arc<[u8]>> {
        if self.value.is_empty() && self.cache.is_some() {
            return None;
        }
        match &self.value {
            StorageBytes::Shared(arc) => Some(Arc::clone(arc)),
            StorageBytes::Inline { .. } | StorageBytes::Owned(_) => None,
        }
    }

    /// Returns the value bytes, borrowing when possible and falling back to
    /// cache materialisation when the raw bytes are empty.
    #[must_use]
    pub fn value_bytes(&self) -> Cow<'_, [u8]> {
        match self.cache.as_ref() {
            Some(cache) if self.value.is_empty() => Cow::Owned(cache.to_bytes()),
            _ => Cow::Borrowed(self.value.as_slice()),
        }
    }

    /// Consumes the item and returns the raw value bytes without cloning when
    /// this item owns the sole `Arc<Vec<u8>>` handle.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        if !self.value.is_empty() || self.cache.is_none() {
            return self.value.into_vec();
        }
        self.cache.as_ref().unwrap().to_bytes()
    }

    /// Returns a mutable reference to the raw value bytes when this item is
    /// mutable, uncached, and backed by a uniquely owned `Vec<u8>`.
    #[inline]
    pub(crate) fn try_value_mut_in_place(&mut self) -> Option<&mut Vec<u8>> {
        if self.is_constant || self.cache.is_some() {
            return None;
        }
        self.value.try_vec_mut()
    }

    /// Sets the stored value and clears the cache.
    pub fn set_value(&mut self, value: Vec<u8>) {
        self.value = StorageBytes::from_vec(value);
        self.cache = None;
    }

    /// Returns whether this item is constant.
    #[must_use]
    pub const fn is_constant(&self) -> bool {
        self.is_constant
    }

    /// Returns the size of the stored value.
    #[must_use]
    pub fn size(&self) -> usize {
        self.value.len()
    }

    /// Sets the opaque cache value.
    pub fn set_cache(&mut self, cache: Box<dyn CacheProvider>) {
        self.cache = Some(cache);
    }

    /// Returns a reference to the cache, if present.
    #[must_use]
    pub fn cache(&self) -> Option<&dyn CacheProvider> {
        self.cache.as_deref()
    }

    /// Returns `true` when a cache is present.
    #[must_use]
    pub fn has_cache(&self) -> bool {
        self.cache.is_some()
    }

    /// Clears the cache without affecting the stored bytes.
    pub fn clear_cache(&mut self) {
        self.cache = None;
    }

    /// Clears the stored bytes without affecting the cache.
    ///
    /// This is used by higher-level crates (e.g. neo-core) when setting a
    /// cache-backed value that should materialise lazily.
    pub fn clear_value(&mut self) {
        if !self.value.is_empty() {
            self.value = StorageBytes::empty();
        }
    }

    /// Materialises the cache into the value bytes (no-op when bytes are
    /// already populated or no cache is present).
    pub fn seal(&mut self) {
        if self.value.is_empty() {
            self.value = StorageBytes::from_vec(self.to_value());
        }
    }

    /// Copies value, cache, and constant flag from another instance.
    pub fn from_replica(&mut self, replica: &StorageItem) {
        self.value = replica.value.clone();
        self.is_constant = replica.is_constant;
        self.cache = replica.cache.as_ref().map(|c| c.clone_box());
    }

    /// Serialize the value to a byte vector.
    pub fn serialize(&self) -> Vec<u8> {
        self.to_value()
    }

    /// Convenience helper to populate the value from raw bytes.
    pub fn deserialize_from_bytes(&mut self, data: &[u8]) {
        self.value = StorageBytes::from_slice(data);
        self.cache = None;
    }
}

// Manual impls needed because `dyn CacheProvider` does not satisfy
// the derive requirements for Clone / PartialEq / Debug / Default.

impl Clone for StorageItem {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
            is_constant: self.is_constant,
            cache: self.cache.as_ref().map(|c| c.clone_box()),
        }
    }
}

impl PartialEq for StorageItem {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value && self.is_constant == other.is_constant
    }
}

impl Eq for StorageItem {}

crate::impl_default_via_new!(StorageItem);

impl fmt::Debug for StorageItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageItem")
            .field("value", &self.value)
            .field("is_constant", &self.is_constant)
            .field("has_cache", &self.cache.is_some())
            .finish()
    }
}

impl fmt::Display for StorageItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value_array = self.to_value();
        write!(
            f,
            "Value = {{ {} }}",
            value_array
                .iter()
                .map(|b| format!("0x{b:02x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

impl From<Vec<u8>> for StorageItem {
    fn from(value: Vec<u8>) -> Self {
        Self::from_bytes(value)
    }
}

impl From<&[u8]> for StorageItem {
    fn from(value: &[u8]) -> Self {
        Self::from_slice(value)
    }
}

/// Implement `StorageValue` trait from neo-primitives.
///
/// This allows `StorageItem` to be used with generic storage abstractions
/// that require the `StorageValue` trait, breaking the circular dependency
/// between neo-storage and neo-vm.
///
/// # Serialization Format
///
/// The storage format is:
/// - 1 byte: `is_constant` flag (0x00 or 0x01)
/// - N bytes: raw value data
///
/// This matches the expected format for neo-core compatibility.
impl StorageValue for StorageItem {
    fn to_storage_bytes(&self) -> Vec<u8> {
        let raw = self.value.as_slice();
        let mut bytes = Vec::with_capacity(1 + raw.len());
        bytes.push(u8::from(self.is_constant));
        bytes.extend_from_slice(raw);
        bytes
    }

    fn from_storage_bytes(data: &[u8]) -> StorageValueResult<Self> {
        if data.is_empty() {
            return Ok(Self::default());
        }
        let is_constant = data[0] != 0;
        let value = StorageBytes::from_slice(&data[1..]);
        Ok(Self {
            value,
            is_constant,
            cache: None,
        })
    }

    fn storage_size(&self) -> usize {
        1 + self.value.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_storage_item_creation() {
        let item = StorageItem::from_bytes(vec![0xAA, 0xBB]);
        assert_eq!(item.value(), &[0xAA, 0xBB]);
        assert!(!item.is_constant());
    }

    #[test]
    fn test_storage_item_constant() {
        let item = StorageItem::constant(vec![0xCC]);
        assert!(item.is_constant());
    }

    #[test]
    fn test_storage_item_get_value() {
        let item = StorageItem::from_bytes(vec![0x01, 0x02, 0x03]);
        assert_eq!(item.to_value(), vec![0x01, 0x02, 0x03]);
    }

    #[test]
    fn test_storage_item_set_value() {
        let mut item = StorageItem::from_bytes(vec![0x01]);
        item.set_value(vec![0x02, 0x03]);
        assert_eq!(item.value(), &[0x02, 0x03]);
    }

    #[test]
    fn clone_shares_bytes_until_the_value_is_replaced() {
        let mut item = StorageItem::from_bytes(vec![0x01, 0x02, 0x03]);
        let cloned = item.clone();
        assert_eq!(cloned.value(), item.value());
        item.set_value(vec![0x09]);
        assert_eq!(item.value(), &[0x09]);
        assert_eq!(cloned.value(), &[0x01, 0x02, 0x03]);
        item.clear_value();
        assert!(item.value().is_empty());
        assert_eq!(cloned.value(), &[0x01, 0x02, 0x03]);
    }

    #[test]
    fn test_storage_item_size() {
        let item = StorageItem::from_bytes(vec![0x01, 0x02, 0x03, 0x04]);
        assert_eq!(item.size(), 4);
    }

    #[test]
    fn test_storage_item_default() {
        let item = StorageItem::default();
        let empty: &[u8] = &[];
        assert_eq!(item.value(), empty);
        assert!(!item.is_constant());
        assert_eq!(item.size(), 0);
    }

    #[test]
    fn test_storage_item_from_bytes() {
        let item = StorageItem::from_bytes(vec![0xAA, 0xBB]);
        assert_eq!(item.value(), &[0xAA, 0xBB]);
        assert!(!item.is_constant());
    }

    #[test]
    fn test_storage_item_clone() {
        let item1 = StorageItem::from_bytes(vec![0x01, 0x02]);
        let item2 = item1.clone();
        assert_eq!(item1, item2);
    }

    #[test]
    fn test_storage_item_equality() {
        let item1 = StorageItem::from_bytes(vec![0x01]);
        let item2 = StorageItem::from_bytes(vec![0x01]);
        let item3 = StorageItem::from_bytes(vec![0x02]);
        let item4 = StorageItem::constant(vec![0x01]);

        assert_eq!(item1, item2);
        assert_ne!(item1, item3);
        assert_ne!(item1, item4); // Different is_constant flag
    }

    #[test]
    fn test_storage_item_debug() {
        let item = StorageItem::from_bytes(vec![0x01]);
        let debug_str = format!("{item:?}");
        assert!(debug_str.contains("StorageItem"));
    }

    #[test]
    fn test_storage_item_from_vec() {
        let item: StorageItem = vec![0x01, 0x02].into();
        assert_eq!(item.value(), &[0x01, 0x02]);
    }

    #[test]
    fn test_storage_item_from_slice() {
        let bytes: &[u8] = &[0x01, 0x02];
        let item: StorageItem = bytes.into();
        assert_eq!(item.value(), &[0x01, 0x02]);
    }

    #[test]
    fn test_serde_storage_item() {
        let item = StorageItem::constant(vec![0xAA, 0xBB]);
        let serialized = serde_json::to_string(&item).unwrap();
        let deserialized: StorageItem = serde_json::from_str(&serialized).unwrap();
        assert_eq!(item, deserialized);
        assert!(deserialized.is_constant());
    }

    #[test]
    fn test_storage_item_to_storage_bytes() {
        let item = StorageItem::from_bytes(vec![0xAA, 0xBB, 0xCC]);
        let bytes = item.to_storage_bytes();
        assert_eq!(bytes[0], 0x00);
        assert_eq!(&bytes[1..], &[0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn test_storage_item_to_storage_bytes_constant() {
        let item = StorageItem::constant(vec![0x01, 0x02]);
        let bytes = item.to_storage_bytes();
        assert_eq!(bytes[0], 0x01);
        assert_eq!(&bytes[1..], &[0x01, 0x02]);
    }

    #[test]
    fn test_storage_item_from_storage_bytes() {
        let data = vec![0x00, 0xAA, 0xBB];
        let item = StorageItem::from_storage_bytes(&data).unwrap();
        assert!(!item.is_constant());
        assert_eq!(item.value(), &[0xAA, 0xBB]);
    }

    #[test]
    fn test_storage_item_from_storage_bytes_constant() {
        let data = vec![0x01, 0x11, 0x22, 0x33];
        let item = StorageItem::from_storage_bytes(&data).unwrap();
        assert!(item.is_constant());
        assert_eq!(item.value(), &[0x11, 0x22, 0x33]);
    }

    #[test]
    fn test_storage_item_from_storage_bytes_empty() {
        let data: &[u8] = &[];
        let item = StorageItem::from_storage_bytes(data).unwrap();
        assert!(!item.is_constant());
        let empty: &[u8] = &[];
        assert_eq!(item.value(), empty);
    }

    #[test]
    fn test_storage_item_from_storage_bytes_only_flag() {
        let data = vec![0x01];
        let item = StorageItem::from_storage_bytes(&data).unwrap();
        assert!(item.is_constant());
        let empty: &[u8] = &[];
        assert_eq!(item.value(), empty);
    }

    #[test]
    fn test_storage_item_storage_size() {
        let item = StorageItem::from_bytes(vec![0x01, 0x02, 0x03]);
        assert_eq!(item.storage_size(), 4);
    }

    #[test]
    fn test_storage_item_storage_size_empty() {
        let item = StorageItem::from_bytes(vec![]);
        assert_eq!(item.storage_size(), 1);
    }

    #[test]
    fn test_storage_item_roundtrip() {
        let original = StorageItem::from_bytes(vec![0x00, 0xFF, 0x12, 0x34]);
        let bytes = original.to_storage_bytes();
        let restored = StorageItem::from_storage_bytes(&bytes).unwrap();
        assert_eq!(original.value(), restored.value());
        assert_eq!(original.is_constant(), restored.is_constant());
    }

    #[test]
    fn test_storage_item_roundtrip_constant() {
        let original = StorageItem::constant(vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let bytes = original.to_storage_bytes();
        let restored = StorageItem::from_storage_bytes(&bytes).unwrap();
        assert_eq!(original.value(), restored.value());
        assert_eq!(original.is_constant(), restored.is_constant());
    }

    #[test]
    fn test_storage_item_roundtrip_large() {
        let large_data: Vec<u8> = (0..1000).map(|i| (i % 256) as u8).collect();
        let original = StorageItem::from_bytes(large_data.clone());
        let bytes = original.to_storage_bytes();
        let restored = StorageItem::from_storage_bytes(&bytes).unwrap();
        assert_eq!(original.value(), restored.value());
        assert_eq!(original.storage_size(), 1001);
    }

    #[test]
    fn test_storage_item_istorage_value_trait_object() {
        fn use_storage_value<V: StorageValue>(value: &V) -> usize {
            value.storage_size()
        }

        let item = StorageItem::from_bytes(vec![0x01, 0x02, 0x03]);
        assert_eq!(use_storage_value(&item), 4);
    }

    #[test]
    fn test_value_bytes_borrowed() {
        let item = StorageItem::from_bytes(vec![0x01, 0x02]);
        match item.value_bytes() {
            Cow::Borrowed(_) => {}
            Cow::Owned(_) => panic!("expected borrowed"),
        }
    }

    #[test]
    fn test_seal_no_cache() {
        let mut item = StorageItem::from_bytes(vec![0x01]);
        item.seal();
        assert_eq!(item.value(), &[0x01]);
    }

    #[test]
    fn test_from_replica() {
        let item1 = StorageItem::constant(vec![0xAA]);
        let mut item2 = StorageItem::new();
        item2.from_replica(&item1);
        assert_eq!(item2.value(), &[0xAA]);
        assert!(item2.is_constant());
    }

    #[test]
    fn test_serialize() {
        let item = StorageItem::from_bytes(vec![0x01, 0x02]);
        assert_eq!(item.serialize(), vec![0x01, 0x02]);
    }

    #[test]
    fn test_deserialize_from_bytes() {
        let mut item = StorageItem::new();
        item.deserialize_from_bytes(&[0xAA, 0xBB]);
        assert_eq!(item.value(), &[0xAA, 0xBB]);
    }

    #[test]
    fn inline_and_shared_storage_bytes_tiers() {
        let inline_32 = [0x42u8; STORAGE_BYTES_INLINE_CAP];
        let mut item_inline = StorageItem::from_slice(&inline_32);
        assert!(matches!(item_inline.value, StorageBytes::Inline { .. }));
        assert_eq!(item_inline.value(), &inline_32);
        assert!(item_inline.try_value_mut_in_place().is_none());

        let shared_33 = [0x77u8; STORAGE_BYTES_INLINE_CAP + 1];
        let mut item_shared = StorageItem::from_slice(&shared_33);
        assert!(matches!(item_shared.value, StorageBytes::Shared(_)));
        assert_eq!(item_shared.value(), &shared_33);
        assert!(item_shared.try_value_mut_in_place().is_none());
        let cloned_shared = item_shared.clone();
        assert_eq!(item_shared.value().as_ptr(), cloned_shared.value().as_ptr());

        let owned_33 = vec![0x99u8; STORAGE_BYTES_INLINE_CAP + 1];
        let mut item_owned = StorageItem::from_bytes(owned_33.clone());
        assert!(matches!(item_owned.value, StorageBytes::Owned(_)));
        assert!(item_owned.try_value_mut_in_place().is_some());
        assert_eq!(item_owned.into_bytes(), owned_33);
    }
}
