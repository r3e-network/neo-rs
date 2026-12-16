//! StorageIterator - matches C# Neo.SmartContract.Iterators.StorageIterator exactly

use neo_primitives::FindOptions;
use neo_storage::persistence::{LiveStorageItem, PersistenceDataCache, live_storage_item};
use neo_storage::{SeekDirection, StorageItem, StorageKey};
use neo_vm::binary_serializer::BinarySerializer;
use neo_vm::{ExecutionEngineLimits, StackItem};
use std::sync::Arc;

use crate::iterators::iterator::StorageIterator as Iter;

type LazyTransformFn = Arc<
    dyn Fn(StorageKey, StorageItem) -> Result<Option<(StorageKey, StorageItem)>, String>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct LazyTransform(LazyTransformFn);

impl std::fmt::Debug for LazyTransform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LazyTransform(..)")
    }
}

#[derive(Debug)]
struct LazyFindQuery {
    context_id: i32,
    prefix: Vec<u8>,
    start_suffix: Option<Vec<u8>>,
    direction: SeekDirection,
    transform: Option<LazyTransform>,
}

/// Storage iterator for iterating over storage items (matches C# StorageIterator)
#[derive(Debug)]
pub struct StorageIterator {
    /// Materialized entries holding live tracked item cells where applicable
    items: Vec<(StorageKey, LiveStorageItem)>,
    /// Deferred query evaluated on first `next()` (C# lazy `IEnumerable` parity)
    lazy_query: Option<LazyFindQuery>,
    /// Live snapshot backing deferred materialization
    snapshot: Option<Arc<PersistenceDataCache>>,
    /// Per-step filter/projection evaluated during `try_next()` over live cells
    transform: Option<LazyTransform>,
    /// Current transformed entry produced by `try_next()` when `transform` is set
    current_mapped: Option<(StorageKey, StorageItem)>,
    /// Current position
    current: Option<usize>,
    /// Final yielded entry retained when `try_next()` reaches end-of-stream (C# `Current`).
    last_entry: Option<(StorageKey, LiveStorageItem)>,
    /// Prefix length to remove
    prefix_length: usize,
    /// Find options
    options: FindOptions,
    /// Set once iteration has reached the end or been disposed.
    exhausted: bool,
}

impl StorageIterator {
    /// Creates a new materialized storage iterator
    pub fn new(
        items: Vec<(StorageKey, StorageItem)>,
        prefix_length: usize,
        options: FindOptions,
    ) -> Self {
        let live_items = items
            .into_iter()
            .map(|(k, v)| (k, live_storage_item(v)))
            .collect();
        Self {
            items: live_items,
            lazy_query: None,
            snapshot: None,
            transform: None,
            current_mapped: None,
            current: None,
            last_entry: None,
            prefix_length,
            options,
            exhausted: false,
        }
    }

    /// Creates a lazy storage iterator evaluated on first `next()`, reading live
    /// storage item mutations from `snapshot` matching C# `DataCache.FindInternal`.
    pub(crate) fn new_lazy(
        snapshot: Arc<PersistenceDataCache>,
        context_id: i32,
        prefix: Vec<u8>,
        start_suffix: Option<Vec<u8>>,
        direction: SeekDirection,
        options: FindOptions,
    ) -> Self {
        let prefix_length = prefix.len();
        Self {
            items: Vec::new(),
            lazy_query: Some(LazyFindQuery {
                context_id,
                prefix,
                start_suffix,
                direction,
                transform: None,
            }),
            snapshot: Some(snapshot),
            transform: None,
            current_mapped: None,
            current: None,
            last_entry: None,
            prefix_length,
            options,
            exhausted: false,
        }
    }

    /// Creates a lazy storage iterator with a per-entry filter/projection applied
    /// per step during `next()` over live storage cells (matching C# lazy LINQ).
    pub fn new_lazy_mapped<F>(
        snapshot: Arc<PersistenceDataCache>,
        context_id: i32,
        prefix: Vec<u8>,
        strip_prefix_len: usize,
        direction: SeekDirection,
        options: FindOptions,
        transform: F,
    ) -> Self
    where
        F: Fn(StorageKey, StorageItem) -> Result<Option<(StorageKey, StorageItem)>, String>
            + Send
            + Sync
            + 'static,
    {
        Self {
            items: Vec::new(),
            lazy_query: Some(LazyFindQuery {
                context_id,
                prefix,
                start_suffix: None,
                direction,
                transform: Some(LazyTransform(Arc::new(transform))),
            }),
            snapshot: Some(snapshot),
            transform: None,
            current_mapped: None,
            current: None,
            last_entry: None,
            prefix_length: strip_prefix_len,
            options,
            exhausted: false,
        }
    }

    /// Evaluates the deferred storage scan on first `next()`, returning the
    /// scanned range & keys when RW instrumentation is active (`track_rw == true`).
    pub(crate) fn materialize_if_needed(
        &mut self,
        track_rw: bool,
    ) -> Result<Option<(i32, Vec<u8>, Vec<StorageKey>)>, String> {
        let Some(query) = self.lazy_query.take() else {
            return Ok(None);
        };
        let Some(snapshot) = self.snapshot.as_ref() else {
            return Ok(None);
        };
        let search_key = StorageKey::new(query.context_id, query.prefix.clone());
        let iter = snapshot.find_live_items(Some(&search_key), query.direction);
        let entries: Vec<(StorageKey, LiveStorageItem)> = match &query.start_suffix {
            Some(start_suffix) => iter
                .filter(|(key, _)| match query.direction {
                    SeekDirection::Forward => key.suffix() >= start_suffix.as_slice(),
                    SeekDirection::Backward => key.suffix() <= start_suffix.as_slice(),
                })
                .collect(),
            None => iter.collect(),
        };
        self.items = entries;
        self.transform = query.transform;
        if track_rw {
            let keys = self.items.iter().map(|(key, _)| key.clone()).collect();
            Ok(Some((query.context_id, query.prefix, keys)))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn trace_position(&self) -> (Option<usize>, usize, Option<Vec<u8>>) {
        (
            self.current,
            self.items.len(),
            self.current
                .and_then(|index| self.items.get(index))
                .map(|(key, _)| key.suffix().to_vec()),
        )
    }

    /// Creates from an iterator
    pub fn from_iter<I>(iter: I, prefix_length: usize, options: FindOptions) -> Self
    where
        I: Iterator<Item = (StorageKey, StorageItem)>,
    {
        Self::new(iter.collect(), prefix_length, options)
    }

    /// Returns the current value together with the number of bytes deserialized,
    /// enforcing caller-supplied `ExecutionEngineLimits` when deserializing values.
    pub(crate) fn try_value_with_bytes(
        &self,
        limits: &ExecutionEngineLimits,
    ) -> Result<(StackItem, i64), String> {
        let (key, cell, owned_raw) = if self.exhausted {
            if let Some((mapped_key, mapped_item)) = &self.current_mapped {
                (mapped_key, None, Some(mapped_item.value_bytes().to_vec()))
            } else if let Some((last_key, last_cell)) = &self.last_entry {
                (last_key, Some(last_cell), None)
            } else {
                return Err("Iterator has already ended".to_string());
            }
        } else {
            let Some(idx) = self.current else {
                return Err("Iterator is not positioned at a valid element".to_string());
            };
            let Some((item_key, item_cell)) = self.items.get(idx) else {
                return Err("Iterator is out of range".to_string());
            };
            if let Some((mapped_key, mapped_item)) = &self.current_mapped {
                (mapped_key, None, Some(mapped_item.value_bytes().to_vec()))
            } else {
                (item_key, Some(item_cell), None)
            }
        };
        self.value_with_bytes_for_entry(key, cell, owned_raw, limits)
    }

    /// Returns the current value together with the number of bytes deserialized
    /// to produce it (C# v3.11.2 `StorageIterator.Value(out int bytesDeserialized)`).
    pub(crate) fn value_with_bytes(&self) -> (StackItem, i64) {
        self.try_value_with_bytes(&ExecutionEngineLimits::default())
            .unwrap_or((StackItem::Null, 0))
    }

    fn value_with_bytes_for_entry(
        &self,
        key: &StorageKey,
        cell: Option<&LiveStorageItem>,
        owned_raw: Option<Vec<u8>>,
        limits: &ExecutionEngineLimits,
    ) -> Result<(StackItem, i64), String> {
        // Get key bytes
        let mut key_bytes = key.suffix().to_vec();

        // Remove prefix if requested
        if self.options.contains(FindOptions::RemovePrefix) && key_bytes.len() >= self.prefix_length
        {
            key_bytes = key_bytes[self.prefix_length..].to_vec();
        }

        // Fast path for KeysOnly without value-transform options: avoid cloning raw storage values.
        if self.options.contains(FindOptions::KeysOnly)
            && !self.options.intersects(
                FindOptions::ValuesOnly
                    | FindOptions::DeserializeValues
                    | FindOptions::PickField0
                    | FindOptions::PickField1,
            )
        {
            return Ok((StackItem::from_byte_string(key_bytes), 0));
        }

        // Read the StorageItem cell captured at Seek time: updated in-place on Put
        // for keys that were in `_dictionary`, untouched by Delete or newly added keys.
        let raw_value = match owned_raw {
            Some(bytes) => bytes,
            None => cell
                .expect("cell must be present when owned_raw is None")
                .read()
                .value_bytes()
                .to_vec(),
        };
        let mut bytes_deserialized = 0i64;
        let mut value_item = if self.options.contains(FindOptions::DeserializeValues) {
            let (item, bytes_read) =
                BinarySerializer::deserialize_with_bytes_read(&raw_value, limits, None)?;
            bytes_deserialized = bytes_read;
            item
        } else {
            StackItem::from_byte_string(raw_value)
        };

        // Pick field if requested
        if self.options.contains(FindOptions::PickField0) {
            value_item = match value_item {
                StackItem::Array(array) => array
                    .items()
                    .first()
                    .cloned()
                    .ok_or_else(|| "PickField0 index out of bounds".to_string())?,
                StackItem::Struct(struct_item) => struct_item
                    .items()
                    .first()
                    .cloned()
                    .ok_or_else(|| "PickField0 index out of bounds".to_string())?,
                _ => return Err("PickField0 requires an Array or Struct value".to_string()),
            };
        } else if self.options.contains(FindOptions::PickField1) {
            value_item = match value_item {
                StackItem::Array(array) => array
                    .items()
                    .get(1)
                    .cloned()
                    .ok_or_else(|| "PickField1 index out of bounds".to_string())?,
                StackItem::Struct(struct_item) => struct_item
                    .items()
                    .get(1)
                    .cloned()
                    .ok_or_else(|| "PickField1 index out of bounds".to_string())?,
                _ => return Err("PickField1 requires an Array or Struct value".to_string()),
            };
        }

        // Return based on options
        let result = if self.options.contains(FindOptions::KeysOnly) {
            StackItem::from_byte_string(key_bytes)
        } else if self.options.contains(FindOptions::ValuesOnly) {
            value_item
        } else {
            // Return struct with key and value
            StackItem::from_struct(vec![StackItem::from_byte_string(key_bytes), value_item])
        };
        Ok((result, bytes_deserialized))
    }
    /// Advances the iterator, returning an error if a lazy transform fails
    /// (e.g., `TemporaryStorage.find` iterated without a persisting block).
    pub fn try_next(&mut self) -> Result<bool, String> {
        if self.exhausted {
            return Ok(false);
        }
        let _ = self.materialize_if_needed(false)?;
        if let Some(transform) = self.transform.as_ref() {
            let mut next_idx = self.current.map_or(0, |idx| idx + 1);
            while next_idx < self.items.len() {
                let (key, cell) = &self.items[next_idx];
                let live_item = cell.read().clone();
                if let Some((mapped_key, mapped_item)) = (transform.0)(key.clone(), live_item)? {
                    self.current = Some(next_idx);
                    self.current_mapped = Some((mapped_key, mapped_item));
                    return Ok(true);
                }
                next_idx += 1;
            }
            let last_entry = self.current.and_then(|idx| self.items.get(idx).cloned());
            let last_mapped = self.current_mapped.take();
            self.dispose();
            self.last_entry = last_entry;
            self.current_mapped = last_mapped;
            return Ok(false);
        }
        Ok(match self.current {
            None => {
                if !self.items.is_empty() {
                    self.current = Some(0);
                    true
                } else {
                    self.dispose();
                    false
                }
            }
            Some(idx) => {
                if idx + 1 < self.items.len() {
                    self.current = Some(idx + 1);
                    true
                } else {
                    let last_entry = self.items.get(idx).cloned();
                    self.dispose();
                    self.last_entry = last_entry;
                    false
                }
            }
        })
    }
}

impl Iter for StorageIterator {
    fn next(&mut self) -> bool {
        self.try_next().unwrap_or(false)
    }

    fn value(&self) -> StackItem {
        self.value_with_bytes().0
    }

    fn dispose(&mut self) {
        self.items.clear();
        self.items.shrink_to_fit();
        self.lazy_query = None;
        self.snapshot = None;
        self.transform = None;
        self.current_mapped = None;
        self.current = None;
        self.last_entry = None;
        self.exhausted = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_items(count: usize) -> Vec<(StorageKey, StorageItem)> {
        (0..count)
            .map(|i| {
                let mut key_data = vec![0xAA, 0xBB]; // prefix
                key_data.push(i as u8);
                let key = StorageKey::new(1, key_data);
                let mut item = StorageItem::new();
                item.deserialize_from_bytes(&[i as u8]);
                (key, item)
            })
            .collect()
    }

    #[test]
    fn new_creates_iterator_at_start() {
        let items = create_test_items(3);
        let iter = StorageIterator::new(items, 0, FindOptions::None);
        assert!(iter.current.is_none());
    }

    #[test]
    fn next_advances_to_first_item() {
        let items = create_test_items(3);
        let mut iter = StorageIterator::new(items, 0, FindOptions::None);
        assert!(iter.next());
        assert_eq!(iter.current, Some(0));
    }

    #[test]
    fn next_advances_through_all_items() {
        let items = create_test_items(3);
        let mut iter = StorageIterator::new(items, 0, FindOptions::None);

        assert!(iter.next()); // 0
        assert!(iter.next()); // 1
        assert!(iter.next()); // 2
        assert!(!iter.next()); // end
    }

    #[test]
    fn next_returns_false_for_empty_iterator() {
        let iter = StorageIterator::new(vec![], 0, FindOptions::None);
        let mut iter = iter;
        assert!(!iter.next());
    }

    #[test]
    fn value_returns_null_before_first_next() {
        let items = create_test_items(3);
        let iter = StorageIterator::new(items, 0, FindOptions::None);
        assert_eq!(iter.value(), StackItem::Null);
    }

    #[test]
    fn value_returns_struct_with_key_and_value_by_default() {
        let items = create_test_items(1);
        let mut iter = StorageIterator::new(items, 0, FindOptions::None);
        iter.next();

        let result = iter.value();
        if let StackItem::Struct(s) = result {
            assert_eq!(s.items().len(), 2);
        } else {
            panic!("Expected Struct");
        }
    }

    #[test]
    fn keys_only_option_returns_only_key() {
        let items = create_test_items(1);
        let mut iter = StorageIterator::new(items, 0, FindOptions::KeysOnly);
        iter.next();

        let result = iter.value();
        assert!(matches!(result, StackItem::ByteString(_)));
    }

    #[test]
    fn values_only_option_returns_only_value() {
        let items = create_test_items(1);
        let mut iter = StorageIterator::new(items, 0, FindOptions::ValuesOnly);
        iter.next();

        let result = iter.value();
        assert!(matches!(result, StackItem::ByteString(_)));
    }

    #[test]
    fn remove_prefix_option_strips_prefix_bytes() {
        let items = create_test_items(1);
        let prefix_len = 2;
        let mut iter = StorageIterator::new(
            items,
            prefix_len,
            FindOptions::KeysOnly | FindOptions::RemovePrefix,
        );
        iter.next();

        if let StackItem::ByteString(bytes) = iter.value() {
            // Should only have the suffix byte, prefix removed
            assert_eq!(bytes.len(), 1);
        } else {
            panic!("Expected ByteString");
        }
    }

    #[test]
    fn deserialize_values_option_deserializes_binary_data() {
        let key = StorageKey::new(1, vec![0xAA]);
        let mut item = StorageItem::new();

        // Serialize an array as the value
        let array = StackItem::from_array(vec![
            StackItem::Integer(42.into()),
            StackItem::Boolean(true),
        ]);
        let serialized = BinarySerializer::serialize(&array, &ExecutionEngineLimits::default())
            .expect("serialize");
        item.deserialize_from_bytes(&serialized);

        let items = vec![(key, item)];
        let mut iter = StorageIterator::new(
            items,
            0,
            FindOptions::ValuesOnly | FindOptions::DeserializeValues,
        );
        iter.next();

        let result = iter.value();
        assert!(matches!(result, StackItem::Array(_)));
    }

    #[test]
    fn pick_field0_extracts_first_field() {
        let key = StorageKey::new(1, vec![0xAA]);
        let mut item = StorageItem::new();

        let array = StackItem::from_array(vec![
            StackItem::Integer(42.into()),
            StackItem::Integer(99.into()),
        ]);
        let serialized = BinarySerializer::serialize(&array, &ExecutionEngineLimits::default())
            .expect("serialize");
        item.deserialize_from_bytes(&serialized);

        let items = vec![(key, item)];
        let mut iter = StorageIterator::new(
            items,
            0,
            FindOptions::ValuesOnly | FindOptions::DeserializeValues | FindOptions::PickField0,
        );
        iter.next();

        let result = iter.value();
        // Just verify we got an Integer back
        assert!(matches!(result, StackItem::Integer(_)));
    }

    #[test]
    fn pick_field1_extracts_second_field() {
        let key = StorageKey::new(1, vec![0xAA]);
        let mut item = StorageItem::new();

        let array = StackItem::from_array(vec![
            StackItem::Integer(42.into()),
            StackItem::Integer(99.into()),
        ]);
        let serialized = BinarySerializer::serialize(&array, &ExecutionEngineLimits::default())
            .expect("serialize");
        item.deserialize_from_bytes(&serialized);

        let items = vec![(key, item)];
        let mut iter = StorageIterator::new(
            items,
            0,
            FindOptions::ValuesOnly | FindOptions::DeserializeValues | FindOptions::PickField1,
        );
        iter.next();

        let result = iter.value();
        // Just verify we got an Integer back
        assert!(matches!(result, StackItem::Integer(_)));
    }

    #[test]
    fn dispose_clears_items_and_resets_position() {
        let items = create_test_items(3);
        let mut iter = StorageIterator::new(items, 0, FindOptions::None);
        iter.next();

        iter.dispose();
        assert!(iter.current.is_none());
        assert!(iter.items.is_empty());
    }

    #[test]
    fn from_iter_creates_iterator_from_iterator() {
        let items = create_test_items(3);
        let iter = StorageIterator::from_iter(items.into_iter(), 0, FindOptions::None);
        assert_eq!(iter.items.len(), 3);
    }

    #[test]
    fn multiple_next_calls_after_end_stay_at_end() {
        let items = create_test_items(1);
        let mut iter = StorageIterator::new(items, 0, FindOptions::None);

        assert!(iter.next());
        assert!(!iter.next());
        assert!(!iter.next());
        assert!(!iter.next());
    }

    #[test]
    fn value_after_disposal_returns_null() {
        let items = create_test_items(1);
        let mut iter = StorageIterator::new(items, 0, FindOptions::None);
        iter.next();
        iter.dispose();

        assert_eq!(iter.value(), StackItem::Null);
    }

    #[test]
    fn trace_position_reports_correct_state() {
        let items = create_test_items(3);
        let mut iter = StorageIterator::new(items, 0, FindOptions::None);

        let (pos, len, _) = iter.trace_position();
        assert!(pos.is_none());
        assert_eq!(len, 3);

        iter.next();
        let (pos, len, key) = iter.trace_position();
        assert_eq!(pos, Some(0));
        assert_eq!(len, 3);
        assert!(key.is_some());
    }

    #[test]
    fn try_value_with_bytes_matches_csharp_before_first_exhausted_and_disposed_iterators() {
        let items = create_test_items(1);
        let mut iter = StorageIterator::new(items, 0, FindOptions::None);

        let limits = ExecutionEngineLimits::default();
        assert!(iter.try_value_with_bytes(&limits).is_err());
        assert!(iter.next());
        let current_val = iter
            .try_value_with_bytes(&limits)
            .expect("positioned item")
            .0;
        assert!(!iter.next());
        assert!(!iter.next());
        // Non-empty iterator retains the last yielded element after Next() returns false.
        assert_eq!(
            iter.try_value_with_bytes(&limits)
                .expect("exhausted non-empty iterator retains last entry")
                .0,
            current_val
        );

        iter.dispose();
        assert!(iter.try_value_with_bytes(&limits).is_err());

        // Empty iterator has no last yielded entry after Next() returns false.
        let mut empty = StorageIterator::new(Vec::new(), 0, FindOptions::None);
        assert!(empty.try_value_with_bytes(&limits).is_err());
        assert!(!empty.next());
        assert!(empty.try_value_with_bytes(&limits).is_err());
    }

    #[test]
    fn deserialized_byte_length_handles_deep_nesting_iteratively() {
        let mut current = StackItem::from_byte_string(vec![1, 2, 3]);
        for _ in 0..2000 {
            current = StackItem::from_array(vec![current]);
        }
        let encoded =
            BinarySerializer::serialize(&current, &ExecutionEngineLimits::default()).unwrap();
        let (_, bytes_read) = BinarySerializer::deserialize_with_bytes_read(
            &encoded,
            &ExecutionEngineLimits::default(),
            None,
        )
        .unwrap();
        assert_eq!(bytes_read, 3);
    }

    #[test]
    fn try_value_with_bytes_propagates_deserialize_and_pick_field_errors() {
        let invalid_serialized = vec![(
            StorageKey::new(1, b"bad".to_vec()),
            StorageItem::from_bytes(vec![0xff, 0xff]),
        )];
        let mut iter = StorageIterator::new(invalid_serialized, 0, FindOptions::DeserializeValues);
        let limits = ExecutionEngineLimits::default();
        assert!(iter.next());
        assert!(iter.try_value_with_bytes(&limits).is_err());

        let scalar_item = vec![(
            StorageKey::new(1, b"scalar".to_vec()),
            StorageItem::from_bytes(b"not-an-array".to_vec()),
        )];
        let mut pick0 = StorageIterator::new(scalar_item, 0, FindOptions::PickField0);
        assert!(pick0.next());
        assert!(pick0.try_value_with_bytes(&limits).is_err());

        let one_elem_array = BinarySerializer::serialize(
            &StackItem::from_array(vec![StackItem::from_int(7)]),
            &limits,
        )
        .unwrap();
        let short_array = vec![(
            StorageKey::new(1, b"short".to_vec()),
            StorageItem::from_bytes(one_elem_array),
        )];
        let mut pick1 = StorageIterator::new(
            short_array,
            0,
            FindOptions::DeserializeValues | FindOptions::PickField1,
        );
        assert!(pick1.next());
        assert!(pick1.try_value_with_bytes(&limits).is_err());
    }

    #[test]
    fn lazy_iterator_matches_csharp_datacache_seek_on_put_and_delete() {
        let k_tracked = StorageKey::new(1, vec![0x01, 0x01]);
        let k_uncached = StorageKey::new(1, vec![0x01, 0x02]);
        let store_rows = vec![
            (k_tracked.clone(), StorageItem::from_bytes(b"old1".to_vec())),
            (
                k_uncached.clone(),
                StorageItem::from_bytes(b"old2".to_vec()),
            ),
        ];
        let backing_get = store_rows.clone();
        let snapshot = Arc::new(PersistenceDataCache::new_with_store(
            false,
            Some(Arc::new(move |key| {
                backing_get
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
            })),
            Some(Arc::new(move |_, _| store_rows.clone())),
        ));

        // Track `k_tracked` via Get BEFORE Find, leaving `k_uncached` untracked.
        let tracked_item = snapshot.get(&k_tracked).expect("present");
        snapshot.ensure_read_tracked(&k_tracked, &tracked_item);

        let mut iter = StorageIterator::new_lazy(
            Arc::clone(&snapshot),
            1,
            vec![0x01],
            None,
            SeekDirection::Forward,
            FindOptions::ValuesOnly,
        );

        // Advance to first item so lazy Seek materializes (capturing live cell for `k_tracked`
        // and uncached cell for `k_uncached`), then mutate both mid-iteration.
        assert!(iter.next());
        snapshot.update(k_tracked.clone(), StorageItem::from_bytes(b"new1".to_vec()));
        snapshot.update(
            k_uncached.clone(),
            StorageItem::from_bytes(b"new2".to_vec()),
        );
        // Deleting `k_tracked` after Seek preserves its updated live cell value.
        snapshot.delete(&k_tracked);
        assert_eq!(iter.value(), StackItem::from_byte_string(b"new1"));

        // Uncached backing entry retains its Seek-time value despite subsequent Update.
        assert!(iter.next());
        assert_eq!(iter.value(), StackItem::from_byte_string(b"old2"));
    }

    #[test]
    fn exhausted_iterator_releases_backing_items() {
        let rows = vec![(
            StorageKey::new(1, b"k1".to_vec()),
            StorageItem::from_bytes(b"v1".to_vec()),
        )];
        let mut iter = StorageIterator::new(rows, 0, FindOptions::None);
        assert_eq!(iter.items.len(), 1);
        assert!(iter.next());
        assert_eq!(iter.items.len(), 1);
        assert!(!iter.next());
        assert!(iter.items.is_empty());
        assert!(iter.snapshot.is_none());
        assert!(iter.lazy_query.is_none());
        // Non-empty iterator retains the last yielded element after Next() -> false,
        // matching C# StorageIterator / IEnumerator.Current.
        assert_eq!(
            iter.try_value_with_bytes(&ExecutionEngineLimits::default())
                .expect("last yielded entry retained after exhaustion")
                .0,
            StackItem::from_struct(vec![
                StackItem::from_byte_string(b"k1"),
                StackItem::from_byte_string(b"v1"),
            ])
        );

        // Empty iterator returns false and errs on Value().
        let mut empty = StorageIterator::new(Vec::new(), 0, FindOptions::None);
        assert!(
            empty
                .try_value_with_bytes(&ExecutionEngineLimits::default())
                .is_err()
        );
        assert!(!empty.next());
        assert!(
            empty
                .try_value_with_bytes(&ExecutionEngineLimits::default())
                .is_err()
        );
    }
}
