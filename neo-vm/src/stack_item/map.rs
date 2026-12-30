#![allow(clippy::mutable_key_type)]

//! Map stack item implementation for the Neo Virtual Machine.
//!
//! This module provides the Map stack item implementation used in the Neo VM.

use crate::StackItemType;
use crate::VmOrderedDictionary;
use crate::error::{VmError, VmResult};
use crate::next_stack_item_id;
use crate::reference_counter::{StackReferenceRelease, SubItems};
use crate::stack_item::StackItem;
use crate::stack_item::vm_bytes::VmBytes;
use crate::stack_item::vm_integer::VmIntegerView;
use num_traits::ToPrimitive;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::sync::Arc;

const MAX_KEY_SIZE: usize = 64;
const MAP_INDEX_THRESHOLD: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PrimitiveMapKey {
    Bool(bool),
    IntSmall(i64),
    IntMedium([u64; 2]),
    IntBig(Vec<u8>),
    ByteString(VmBytes),
}

impl PrimitiveMapKey {
    fn from_item(item: &StackItem) -> Option<Self> {
        match item {
            StackItem::Boolean(b) => Some(Self::Bool(*b)),
            StackItem::Integer(integer) => match integer.view() {
                VmIntegerView::Small(v) => Some(Self::IntSmall(v)),
                VmIntegerView::Medium(w) => Some(Self::IntMedium(w)),
                VmIntegerView::Large(big) => {
                    if let Some(small) = big.to_i64() {
                        Some(Self::IntSmall(small))
                    } else if let Some(med) = big.to_i128() {
                        Some(Self::IntMedium(
                            crate::stack_item::vm_integer::i128_to_medium(med),
                        ))
                    } else {
                        Some(Self::IntBig(integer.to_signed_bytes_le()))
                    }
                }
            },
            StackItem::ByteString(bytes) => Some(Self::ByteString(bytes.clone())),
            _ => None,
        }
    }
}

/// Represents a map of stack items in the VM.
#[derive(Debug, Clone)]
pub struct Map {
    inner: Arc<Mutex<MapInner>>,
    id: usize,
}

#[derive(Debug)]
pub(crate) struct MapInner {
    /// The items in the map.
    pub(crate) items: VmOrderedDictionary<StackItem, StackItem>,
    /// Optional O(1) hash side-index over `items` activated once size exceeds
    /// `MAP_INDEX_THRESHOLD`, keeping insertion order intact.
    key_index: Option<FxHashMap<PrimitiveMapKey, usize>>,
    /// Number of stack references held on this map (C# `CompoundType.StackReferences`).
    ///
    /// Signed like the C# `int`: VALUES decrements it directly, and a negative
    /// value still reads as stack-referenced.
    stack_references: isize,
    /// Indicates whether the map is read-only.
    is_read_only: bool,
    /// ID of the most recent `ReferenceCounter` tracking this map.
    tracked_engine_id: u64,
}

impl MapInner {
    fn maybe_build_index(&mut self) {
        if self.key_index.is_some() || self.items.len() <= MAP_INDEX_THRESHOLD {
            return;
        }
        let mut index = FxHashMap::with_capacity_and_hasher(self.items.len(), Default::default());
        for (pos, (k, _)) in self.items.iter().enumerate() {
            let Some(pk) = PrimitiveMapKey::from_item(k) else {
                return;
            };
            index.entry(pk).or_insert(pos);
        }
        self.key_index = Some(index);
    }

    fn lookup_value(&self, key: &StackItem) -> Option<&StackItem> {
        if let Some(index) = &self.key_index
            && let Some(pk) = PrimitiveMapKey::from_item(key)
        {
            return index
                .get(&pk)
                .and_then(|&pos| self.items.get_at(pos).map(|(_, v)| v));
        }
        self.items.get(key)
    }

    fn insert_entry(&mut self, key: StackItem, value: StackItem) -> Option<StackItem> {
        if self.key_index.is_none() && self.items.len() >= MAP_INDEX_THRESHOLD {
            self.maybe_build_index();
        }
        if let Some(index) = &mut self.key_index {
            if let Some(pk) = PrimitiveMapKey::from_item(&key) {
                if let Some(&pos) = index.get(&pk) {
                    return self.items.replace_at(pos, value);
                }
                let pos = self.items.push_entry(key, value);
                index.insert(pk, pos);
                return None;
            }
            self.key_index = None;
        }
        self.items.insert(key, value)
    }

    fn remove_by_key(&mut self, key: &StackItem) -> Option<(usize, StackItem)> {
        if let Some(index) = &mut self.key_index
            && let Some(pk) = PrimitiveMapKey::from_item(key)
        {
            let pos = index.remove(&pk)?;
            let removed = self.items.remove_at(pos);
            if removed.is_some() {
                for stored in index.values_mut() {
                    if *stored > pos {
                        *stored -= 1;
                    }
                }
            }
            return removed.map(|(_, v)| (pos, v));
        }
        let pos = self.items.index_of(key)?;
        self.items.remove_at(pos).map(|(_, v)| (pos, v))
    }
}

impl Drop for MapInner {
    fn drop(&mut self) {
        if self
            .items
            .iter()
            .any(|(k, v)| k.may_contain_compounds() || v.may_contain_compounds())
        {
            let entries = std::mem::take(&mut self.items);
            let mut items = Vec::with_capacity(entries.len() * 2);
            for (k, v) in entries {
                if k.may_contain_compounds() {
                    items.push(k);
                }
                if v.may_contain_compounds() {
                    items.push(v);
                }
            }
            crate::stack_item::compound::drop_compound_children(items);
        }
    }
}

/// Outcome of a single-lock `set_with_ref_status` mutation.
#[derive(Debug)]
pub enum MapSetOutcome {
    /// Entry was inserted or replaced under the lock.
    Updated {
        /// Whether the map is currently stack-referenced.
        stack_referenced: bool,
        /// The displaced value, if any.
        replaced: Option<StackItem>,
        /// Copy of the inserted value when `!stack_referenced`, else `Null`.
        item_ref: StackItem,
    },
    /// Map is stack-referenced and the existing entry holds a compound item;
    /// caller must release `displaced`'s stack reference BEFORE mutating.
    DeferredCompound {
        /// Entry key.
        key: StackItem,
        /// New entry value.
        value: StackItem,
        /// Existing compound value (still stored in the map).
        displaced: StackItem,
    },
}

impl Map {
    /// Creates a new map with the specified items.
    ///
    /// As in neo-vm v3.10.1, a map holds no reference counter and none of its
    /// methods touch one: the opcode handlers do the counting.
    pub fn new<T>(items: T) -> Self
    where
        T: Into<VmOrderedDictionary<StackItem, StackItem>>,
    {
        let mut inner = MapInner {
            items: items.into(),
            key_index: None,
            stack_references: 0,
            is_read_only: false,
            tracked_engine_id: 0,
        };
        inner.maybe_build_index();
        Self {
            inner: Arc::new(Mutex::new(inner)),
            id: next_stack_item_id(),
        }
    }

    /// Returns the number of stack references held on this map.
    #[must_use]
    pub fn stack_references(&self) -> isize {
        self.inner.lock().stack_references
    }

    /// Returns whether this map is stack referenced (C# `IsStackReferenced`).
    #[must_use]
    pub fn is_stack_referenced(&self) -> bool {
        self.inner.lock().stack_references != 0
    }

    /// Adds `count` stack references. Returns the sub items when this call
    /// made the map stack referenced.
    pub(crate) fn add_stack_references(&self, count: usize) -> Option<SubItems> {
        let mut inner = self.inner.lock();
        inner.stack_references += count as isize;
        (inner.stack_references == count as isize).then(|| Self::collect_sub_items(&inner))
    }

    /// Adds `count` stack references without touching any sub item
    /// (C# `CompoundType.StackReferences++`).
    pub(crate) fn increment_stack_references(&self, count: usize) {
        let mut inner = self.inner.lock();
        inner.stack_references += count as isize;
    }

    /// Removes `count` stack references without touching any sub item
    /// (C# `CompoundType.StackReferences--`).
    pub(crate) fn decrement_stack_references(&self, count: usize) {
        let mut inner = self.inner.lock();
        inner.stack_references -= count as isize;
    }

    /// Removes one stack reference, if the map is stack referenced.
    pub(crate) fn remove_stack_reference(&self) -> StackReferenceRelease {
        let mut inner = self.inner.lock();
        if inner.stack_references == 0 {
            return StackReferenceRelease::NotReferenced;
        }
        inner.stack_references -= 1;
        if inner.stack_references == 0 {
            StackReferenceRelease::Unreferenced(Self::collect_sub_items(&inner))
        } else {
            StackReferenceRelease::StillReferenced
        }
    }

    /// Takes a snapshot of the sub items (C# `SubItems`).
    pub(crate) fn sub_items(&self) -> SubItems {
        Self::collect_sub_items(&self.inner.lock())
    }

    /// C# `Map.SubItems`: every key, then every value.
    fn collect_sub_items(inner: &MapInner) -> SubItems {
        SubItems::collect(inner.items.keys().chain(inner.items.values()))
    }

    /// Returns the unique identifier for this map (used for reference equality).
    #[inline]
    #[must_use]
    pub const fn id(&self) -> usize {
        self.id
    }

    /// Returns whether the map is marked as read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.inner.lock().is_read_only
    }

    /// Sets the read-only state of the map.
    pub fn set_read_only(&self, read_only: bool) {
        self.inner.lock().is_read_only = read_only;
    }

    /// Gets the items in the map.
    #[must_use]
    pub fn items(&self) -> VmOrderedDictionary<StackItem, StackItem> {
        self.inner.lock().items.clone()
    }

    /// Provides zero-copy read access to the map entries under the lock.
    #[inline]
    pub fn with_items<R>(
        &self,
        f: impl FnOnce(&VmOrderedDictionary<StackItem, StackItem>) -> R,
    ) -> R {
        let inner = self.inner.lock();
        f(&inner.items)
    }

    /// Gets the value for the specified key.
    pub fn get(&self, key: &StackItem) -> VmResult<StackItem> {
        self.validate_key(key)?;
        self.inner.lock().lookup_value(key).cloned().ok_or_else(|| {
            VmError::catchable_exception_msg(format!("Key {key:?} not found in Map."))
        })
    }

    /// Gets the value for the specified key, or `None` if the key is absent
    /// (C# `Map.TryGetValue`).
    pub fn try_get(&self, key: &StackItem) -> VmResult<Option<StackItem>> {
        self.validate_key(key)?;
        Ok(self.inner.lock().lookup_value(key).cloned())
    }

    /// Sets the value for the specified key.
    pub fn set(&self, key: StackItem, value: StackItem) -> VmResult<()> {
        let displaced = {
            let mut inner = self.inner.lock();
            Self::ensure_mutable(&inner)?;
            self.validate_key(&key)?;
            inner.insert_entry(key, value)
        };
        drop(displaced);
        Ok(())
    }

    /// Sets `key -> value` under one lock and one lookup, deferring mutation
    /// when a stack-referenced map would displace a compound value.
    #[inline]
    pub fn set_with_ref_status(
        &self,
        key: StackItem,
        value: StackItem,
        clone_unreferenced_compound: bool,
    ) -> VmResult<MapSetOutcome> {
        // A replaced value is dropped after the lock is released.
        let outcome = {
            let mut inner = self.inner.lock();
            Self::ensure_mutable(&inner)?;
            self.validate_key(&key)?;
            let stack_referenced = inner.stack_references != 0;
            if stack_referenced
                && let Some(existing) = inner.lookup_value(&key)
                && matches!(
                    existing,
                    StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
                )
            {
                return Ok(MapSetOutcome::DeferredCompound {
                    key,
                    value,
                    displaced: existing.clone(),
                });
            }
            let item_ref = if !stack_referenced && clone_unreferenced_compound {
                value.clone()
            } else {
                StackItem::Null
            };
            let replaced = inner.insert_entry(key, value);
            MapSetOutcome::Updated {
                stack_referenced,
                replaced,
                item_ref,
            }
        };
        Ok(outcome)
    }

    /// Removes the value for the specified key, returning `None` if the key is absent.
    pub fn remove_entry(&self, key: &StackItem) -> VmResult<Option<StackItem>> {
        Ok(self.remove_entry_with_index(key)?.map(|(_, value)| value))
    }

    /// Removes the value for the specified key, also reporting the insertion
    /// index the entry occupied.
    ///
    /// neo-vm v3.11.2 `Map.Remove(key, out index)`. REMOVE uses the index to
    /// price the entries that shift down.
    pub fn remove_entry_with_index(&self, key: &StackItem) -> VmResult<Option<(usize, StackItem)>> {
        let mut inner = self.inner.lock();
        Self::ensure_mutable(&inner)?;
        self.validate_key(key)?;
        let removed = inner.remove_by_key(key);
        drop(inner);
        Ok(removed)
    }

    /// Removes the value for the specified key.
    pub fn remove(&self, key: &StackItem) -> VmResult<StackItem> {
        self.remove_entry(key)?
            .ok_or_else(|| VmError::invalid_operation_msg(format!("Key not found: {key:?}")))
    }

    /// Gets the number of items in the map.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock().items.len()
    }

    /// Returns true if the map is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.lock().items.is_empty()
    }

    /// Returns true if the map contains the given key.
    pub fn contains_key(&self, key: &StackItem) -> VmResult<bool> {
        self.validate_key(key)?;
        Ok(self.inner.lock().lookup_value(key).is_some())
    }

    /// Removes all items from the map.
    pub fn clear(&self) -> VmResult<()> {
        // The removed entries are dropped after the lock is released.
        let _removed = {
            let mut inner = self.inner.lock();
            Self::ensure_mutable(&inner)?;
            inner.key_index = None;
            std::mem::take(&mut inner.items)
        };
        Ok(())
    }

    /// Consumes the map and returns the underlying entries.
    #[must_use]
    pub fn into_map(self) -> VmOrderedDictionary<StackItem, StackItem> {
        self.items()
    }

    /// Returns an iterator over the key/value pairs.
    #[must_use]
    pub fn iter(&self) -> std::vec::IntoIter<(StackItem, StackItem)> {
        self.with_items(|items| {
            items
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        })
        .into_iter()
    }

    /// Creates a deep copy of the map.
    pub fn deep_copy(&self) -> VmResult<Self> {
        match StackItem::Map(self.clone()).deep_clone_with_read_only(true) {
            StackItem::Map(copy) => Ok(copy),
            _ => unreachable!("deep_clone_with_read_only preserves Map"),
        }
    }

    /// Gets the type of the stack item.
    #[must_use]
    pub const fn stack_item_type(&self) -> StackItemType {
        StackItemType::Map
    }

    /// One-lock snapshot of the fields the `Debug` renderer prints, as
    /// `(items, id, stack_references, is_read_only)`.
    pub(crate) fn debug_snapshot(
        &self,
    ) -> (
        VmOrderedDictionary<StackItem, StackItem>,
        usize,
        isize,
        bool,
    ) {
        let inner = self.inner.lock();
        (
            inner.items.clone(),
            self.id,
            inner.stack_references,
            inner.is_read_only,
        )
    }

    /// Returns a weak handle to the shared map interior for cycle-breaking on
    /// engine teardown.
    pub(crate) fn downgrade(&self) -> std::sync::Weak<Mutex<MapInner>> {
        Arc::downgrade(&self.inner)
    }

    pub(crate) fn mark_tracked_for_engine(&self, engine_id: u64) -> bool {
        let mut inner = self.inner.lock();
        if inner.tracked_engine_id == engine_id {
            false
        } else {
            inner.tracked_engine_id = engine_id;
            true
        }
    }

    fn ensure_mutable(inner: &MapInner) -> VmResult<()> {
        if inner.is_read_only {
            Err(VmError::invalid_operation_msg(
                "The map is readonly, can not modify.".to_string(),
            ))
        } else {
            Ok(())
        }
    }

    fn validate_key(&self, key: &StackItem) -> VmResult<()> {
        let len = match key {
            StackItem::Boolean(_) => 1,
            StackItem::Integer(integer) => integer.neo_vm_byte_len(),
            StackItem::ByteString(bytes) => bytes.len(),
            _ => {
                return Err(VmError::invalid_type_simple(
                    "Map key must be a PrimitiveType (Boolean, Integer, or ByteString)",
                ));
            }
        };
        if len > MAX_KEY_SIZE {
            return Err(VmError::invalid_operation_msg(format!(
                "The key length exceed the max value. {MAX_KEY_SIZE} at most."
            )));
        }
        Ok(())
    }
}

impl From<Map> for VmOrderedDictionary<StackItem, StackItem> {
    fn from(map: Map) -> Self {
        map.items()
    }
}

impl IntoIterator for &Map {
    type Item = (StackItem, StackItem);
    type IntoIter = std::vec::IntoIter<(StackItem, StackItem)>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigInt;

    #[test]
    fn map_remove_entry_returns_none_for_missing_key() {
        let map = Map::new(Vec::new());
        let missing = StackItem::from_int(BigInt::from(42));
        assert!(
            map.remove_entry(&missing)
                .expect("remove_entry succeeds")
                .is_none()
        );
        assert!(map.remove(&missing).is_err());
    }

    #[test]
    fn map_rejects_null_and_buffer_keys() {
        let map = Map::new(Vec::new());
        assert!(
            map.set(StackItem::Null, StackItem::from_bool(true))
                .is_err()
        );
        assert!(
            map.set(
                StackItem::from_buffer(vec![1, 2, 3]),
                StackItem::from_bool(true)
            )
            .is_err()
        );
        assert!(
            map.set(
                StackItem::from_byte_string(vec![1, 2, 3]),
                StackItem::from_bool(true),
            )
            .is_ok()
        );
    }
}
