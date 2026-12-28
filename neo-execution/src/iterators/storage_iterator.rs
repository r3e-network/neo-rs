//! StorageIterator - matches C# Neo.SmartContract.Iterators.StorageIterator exactly

use neo_primitives::FindOptions;
use neo_storage::persistence::{OverlayStorageItem, PersistenceDataCache};
use neo_storage::{SeekDirection, StorageItem, StorageKey};
use neo_vm::binary_serializer::BinarySerializer;
use neo_vm::{ExecutionEngineLimits, StackItem};
use std::collections::VecDeque;
use std::sync::Arc;

use crate::iterators::iterator::StorageIterator as Iter;

fn pick_compound_field(
    item: StackItem,
    idx: usize,
    err_oob: &str,
    err_type: &str,
) -> Result<StackItem, String> {
    let picked = match item {
        StackItem::Array(mut array) => array
            .with_items_if_unique(|items| {
                items
                    .get_mut(idx)
                    .map(|slot| std::mem::replace(slot, StackItem::Null))
            })
            .unwrap_or_else(|| array.with_items(|items| items.get(idx).cloned())),
        StackItem::Struct(mut structure) => structure
            .with_items_if_unique(|items| {
                items
                    .get_mut(idx)
                    .map(|slot| std::mem::replace(slot, StackItem::Null))
            })
            .unwrap_or_else(|| structure.with_items(|items| items.get(idx).cloned())),
        _ => return Err(err_type.to_string()),
    };
    picked.ok_or_else(|| err_oob.to_string())
}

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

/// Initial backing-store page size for [`PagedLiveCursor`]; keeps small prefix
/// probes cheap while avoiding a second seek on 2–4 entry contract scans, and
/// ramps up (`4 -> 16 -> 64`) on longer scans.
const STORAGE_ITERATOR_INITIAL_PAGE_SIZE: usize = 4;
/// Maximum backing-store entries prefetched per MDBX/store seek page.
/// Bounds per-iterator memory and I/O regardless of total contract prefix size.
const STORAGE_ITERATOR_MAX_PAGE_SIZE: usize = 64;

#[derive(Debug)]
struct LazyFindQuery {
    context_id: i32,
    prefix: Vec<u8>,
    start_suffix: Option<Vec<u8>>,
    direction: SeekDirection,
    transform: Option<LazyTransform>,
}

/// Two-way streaming merge cursor combining Seek-time dirty overlay cells with
/// adaptive (`4 -> 16 -> 64`) backing-store pages.
#[derive(Debug)]
struct PagedLiveCursor {
    prefix_key: StorageKey,
    direction: SeekDirection,
    overlay: VecDeque<(StorageKey, Option<OverlayStorageItem>)>,
    store_page: VecDeque<(StorageKey, StorageItem)>,
    page_size: usize,
    start_inclusive: Option<StorageKey>,
    last_store_key: Option<StorageKey>,
    store_exhausted: bool,
}

impl PagedLiveCursor {
    fn refill_page(&mut self, snapshot: &PersistenceDataCache) {
        if self.store_exhausted || !self.store_page.is_empty() {
            return;
        }
        let start_inc = self.start_inclusive.take();
        let req_size = self.page_size;
        let page = snapshot
            .fetch_backing_page(
                Some(&self.prefix_key),
                start_inc.as_ref(),
                self.last_store_key.as_ref(),
                self.direction,
                req_size,
            )
            .unwrap_or_default();
        self.store_exhausted = page.len() < req_size;
        self.last_store_key = if self.store_exhausted {
            None
        } else {
            page.last().map(|(k, _)| k.clone())
        };
        self.page_size = (req_size * 4).min(STORAGE_ITERATOR_MAX_PAGE_SIZE);
        self.store_page = VecDeque::from(page);
    }

    fn next_entry(
        &mut self,
        snapshot: &PersistenceDataCache,
    ) -> Option<(StorageKey, OverlayStorageItem)> {
        loop {
            self.refill_page(snapshot);
            let overlay_head = self.overlay.front();
            let store_head = self.store_page.front();
            match (store_head, overlay_head) {
                (Some((sk, _)), Some((ok, _))) => {
                    let ord = match self.direction {
                        SeekDirection::Forward => sk.compare_serialized(ok),
                        SeekDirection::Backward => ok.compare_serialized(sk),
                    };
                    match ord {
                        std::cmp::Ordering::Less => {
                            let (k, item) = self.store_page.pop_front().expect("checked front");
                            return Some((k, OverlayStorageItem::Owned(item)));
                        }
                        std::cmp::Ordering::Greater => {
                            let (k, opt_cell) = self.overlay.pop_front().expect("checked front");
                            if let Some(cell) = opt_cell {
                                return Some((k, cell));
                            }
                        }
                        std::cmp::Ordering::Equal => {
                            let _ = self.store_page.pop_front();
                            let (k, opt_cell) = self.overlay.pop_front().expect("checked front");
                            if let Some(cell) = opt_cell {
                                return Some((k, cell));
                            }
                        }
                    }
                }
                (Some(_), None) => {
                    let (k, item) = self.store_page.pop_front().expect("checked front");
                    return Some((k, OverlayStorageItem::Owned(item)));
                }
                (None, Some(_)) => {
                    let (k, opt_cell) = self.overlay.pop_front().expect("checked front");
                    if let Some(cell) = opt_cell {
                        return Some((k, cell));
                    }
                }
                (None, None) => return None,
            }
        }
    }
}

/// Storage iterator for iterating over storage items (matches C# StorageIterator)
#[derive(Debug)]
pub struct StorageIterator {
    /// Materialized entries holding live tracked item cells where applicable
    items: Vec<(StorageKey, OverlayStorageItem)>,
    /// Deferred query evaluated on first `next()` (C# lazy `IEnumerable` parity)
    lazy_query: Option<LazyFindQuery>,
    /// Bounded streaming cursor active on seek-capable backing stores (MDBX / MemoryStore)
    paged: Option<PagedLiveCursor>,
    /// Current entry yielded by `paged` streaming cursor
    paged_current: Option<(StorageKey, OverlayStorageItem)>,
    /// Number of entries yielded so far by `paged`
    paged_yielded: usize,
    /// Live snapshot backing deferred materialization and paged streaming
    snapshot: Option<Arc<PersistenceDataCache>>,
    /// Per-step filter/projection evaluated during `try_next()` over live cells
    transform: Option<LazyTransform>,
    /// Current transformed entry produced by `try_next()` when `transform` is set
    current_mapped: Option<(StorageKey, StorageItem)>,
    /// Current position (for materialized / fallback iteration)
    current: Option<usize>,
    /// Final yielded entry retained when `try_next()` reaches end-of-stream (C# `Current`).
    last_entry: Option<(StorageKey, OverlayStorageItem)>,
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
        let overlay_items = items
            .into_iter()
            .map(|(k, v)| (k, OverlayStorageItem::Owned(v)))
            .collect();
        Self {
            items: overlay_items,
            lazy_query: None,
            paged: None,
            paged_current: None,
            paged_yielded: 0,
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
    /// `start_suffix`, when present, is the full key suffix (`[prefix, start].concat()`),
    /// matching `load_execute_storage.rs` and the fallback filter below.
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
            paged: None,
            paged_current: None,
            paged_yielded: 0,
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
            paged: None,
            paged_current: None,
            paged_yielded: 0,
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

    /// Initializes the deferred storage scan on first `next()`.
    ///
    /// On seek-capable stores (MDBX / `MemoryStore`), installs a bounded
    /// [`PagedLiveCursor`] (`STORAGE_ITERATOR_PAGE_SIZE = 64`) and pushes
    /// `start_suffix` down to the backing cursor instead of eagerly collecting
    /// the entire prefix. Falls back to `find_live_items` only for in-memory
    /// mock caches or child overlays without bounded seek support.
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
        let prefix_key = StorageKey::new(query.context_id, query.prefix.clone());
        self.transform = query.transform;

        if snapshot.can_stream_paged_seek() {
            // `query.start_suffix` already contains `[prefix, start]` (see
            // `load_execute_storage.rs::find_with_start`); do not prepend `query.prefix` again.
            let start_inclusive = query
                .start_suffix
                .as_ref()
                .map(|suffix| StorageKey::new(query.context_id, suffix.clone()));
            let overlay = snapshot.capture_live_overlay_snapshot(
                Some(&prefix_key),
                start_inclusive.as_ref(),
                query.direction,
            );
            self.paged = Some(PagedLiveCursor {
                prefix_key,
                direction: query.direction,
                overlay: VecDeque::from(overlay),
                store_page: VecDeque::new(),
                page_size: STORAGE_ITERATOR_INITIAL_PAGE_SIZE,
                start_inclusive,
                last_store_key: None,
                store_exhausted: false,
            });
            return if track_rw {
                // Prefix read captures any concurrent write to this prefix in Block-STM;
                // yielded keys are recorded incrementally per `next()` instead of cloning
                // the entire backing range up front.
                Ok(Some((query.context_id, query.prefix, Vec::new())))
            } else {
                Ok(None)
            };
        }

        let iter = snapshot.find_live_items(Some(&prefix_key), query.direction);
        let entries: Vec<(StorageKey, OverlayStorageItem)> = match &query.start_suffix {
            Some(start_suffix) => iter
                .filter(|(key, _)| match query.direction {
                    SeekDirection::Forward => key.suffix() >= start_suffix.as_slice(),
                    SeekDirection::Backward => key.suffix() <= start_suffix.as_slice(),
                })
                .map(|(k, cell)| (k, OverlayStorageItem::Live(cell)))
                .collect(),
            None => iter
                .map(|(k, cell)| (k, OverlayStorageItem::Live(cell)))
                .collect(),
        };
        self.items = entries;
        if track_rw {
            let keys = self.items.iter().map(|(key, _)| key.clone()).collect();
            Ok(Some((query.context_id, query.prefix, keys)))
        } else {
            Ok(None)
        }
    }

    /// Returns the storage key currently positioned under this iterator, if any.
    #[inline]
    pub(crate) fn current_storage_key(&self) -> Option<&StorageKey> {
        if let Some((key, _)) = self.paged_current.as_ref() {
            return Some(key);
        }
        self.current
            .and_then(|idx| self.items.get(idx))
            .map(|(key, _)| key)
    }

    pub(crate) fn trace_position(&self) -> (Option<usize>, usize, Option<Vec<u8>>) {
        if let Some((key, _)) = self.paged_current.as_ref() {
            return (
                Some(self.paged_yielded.saturating_sub(1)),
                self.paged_yielded,
                Some(key.suffix().to_vec()),
            );
        }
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
        } else if let Some((mapped_key, mapped_item)) = &self.current_mapped {
            (mapped_key, None, Some(mapped_item.value_bytes().to_vec()))
        } else if let Some((item_key, item_cell)) = &self.paged_current {
            (item_key, Some(item_cell), None)
        } else {
            let Some(idx) = self.current else {
                return Err("Iterator is not positioned at a valid element".to_string());
            };
            let Some((item_key, item_cell)) = self.items.get(idx) else {
                return Err("Iterator is out of range".to_string());
            };
            (item_key, Some(item_cell), None)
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
        cell: Option<&OverlayStorageItem>,
        owned_raw: Option<Vec<u8>>,
        limits: &ExecutionEngineLimits,
    ) -> Result<(StackItem, i64), String> {
        let key_slice = {
            let suffix = key.suffix();
            if self.options.contains(FindOptions::RemovePrefix)
                && suffix.len() >= self.prefix_length
            {
                &suffix[self.prefix_length..]
            } else {
                suffix
            }
        };

        // Fast path for KeysOnly without value-transform options: avoid cloning raw storage values
        // and construct inline VmBytes directly from the borrowed key slice.
        if self.options.contains(FindOptions::KeysOnly)
            && !self.options.intersects(
                FindOptions::ValuesOnly
                    | FindOptions::DeserializeValues
                    | FindOptions::PickField0
                    | FindOptions::PickField1,
            )
        {
            return Ok((StackItem::from_byte_string(key_slice), 0));
        }

        // Read the StorageItem cell captured at Seek time: updated in-place on Put
        // for keys that were in `_dictionary`, untouched by Delete or newly added keys.
        let mut bytes_deserialized = 0i64;
        let mut value_item = if self.options.contains(FindOptions::DeserializeValues) {
            let (item, bytes_read) = match owned_raw.as_deref() {
                Some(bytes) => BinarySerializer::deserialize_with_bytes_read(bytes, limits, None)?,
                None => cell
                    .expect("cell must be present when owned_raw is None")
                    .with_value_bytes(|bytes| {
                        BinarySerializer::deserialize_with_bytes_read(bytes, limits, None)
                    })?,
            };
            bytes_deserialized = bytes_read;
            item
        } else {
            match owned_raw {
                Some(bytes) => StackItem::from_byte_string(bytes),
                None => cell
                    .expect("cell must be present when owned_raw is None")
                    .with_value_bytes(|bytes| StackItem::from_byte_string(bytes)),
            }
        };

        // Pick field if requested
        if self.options.contains(FindOptions::PickField0) {
            value_item = pick_compound_field(
                value_item,
                0,
                "PickField0 index out of bounds",
                "PickField0 requires an Array or Struct value",
            )?;
        } else if self.options.contains(FindOptions::PickField1) {
            value_item = pick_compound_field(
                value_item,
                1,
                "PickField1 index out of bounds",
                "PickField1 requires an Array or Struct value",
            )?;
        }

        // Return based on options (ValuesOnly skips key allocation completely).
        let result = if self.options.contains(FindOptions::KeysOnly) {
            StackItem::from_byte_string(key_slice)
        } else if self.options.contains(FindOptions::ValuesOnly) {
            value_item
        } else {
            StackItem::from_struct(vec![StackItem::from_byte_string(key_slice), value_item])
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
        if let Some(mut cursor) = self.paged.take() {
            let snapshot = self.snapshot.clone();
            let result = if let Some(snapshot) = snapshot.as_deref() {
                let mut found = None;
                while let Some((key, cell)) = cursor.next_entry(snapshot) {
                    if let Some(transform) = self.transform.as_ref() {
                        let live_item = cell.clone_storage_item();
                        match (transform.0)(key.clone(), live_item) {
                            Ok(Some((mapped_key, mapped_item))) => {
                                found = Some((key, cell, Some((mapped_key, mapped_item))));
                                break;
                            }
                            Ok(None) => continue,
                            Err(err) => {
                                self.paged = Some(cursor);
                                return Err(err);
                            }
                        }
                    }
                    found = Some((key, cell, None));
                    break;
                }
                found
            } else {
                None
            };
            return if let Some((key, cell, mapped)) = result {
                self.paged_current = Some((key, cell));
                self.current_mapped = mapped;
                self.paged_yielded += 1;
                self.paged = Some(cursor);
                Ok(true)
            } else {
                let last_entry = self.paged_current.take();
                let last_mapped = self.current_mapped.take();
                self.dispose();
                self.last_entry = last_entry;
                self.current_mapped = last_mapped;
                Ok(false)
            };
        }
        if let Some(transform) = self.transform.as_ref() {
            let mut next_idx = self.current.map_or(0, |idx| idx + 1);
            while next_idx < self.items.len() {
                let (key, cell) = &self.items[next_idx];
                let live_item = cell.clone_storage_item();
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
        self.paged = None;
        self.paged_current = None;
        self.paged_yielded = 0;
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

    #[test]
    fn paged_lazy_iterator_fetches_bounded_page_and_pushes_down_start_suffix() {
        use neo_storage::persistence::providers::MemoryStore;
        use neo_storage::persistence::store::OnNewSnapshotDelegate;
        use neo_storage::persistence::{
            ReadOnlyStore, ReadOnlyStoreGeneric, Store, StoreCache, WriteStore,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingStore {
            inner: MemoryStore,
            seek_rows_returned: Arc<AtomicUsize>,
        }

        impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for CountingStore {
            fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
                self.inner.try_get(key)
            }

            fn find(
                &self,
                prefix: Option<&StorageKey>,
                dir: SeekDirection,
            ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
                self.inner.find(prefix, dir)
            }
        }

        impl ReadOnlyStore for CountingStore {
            fn seek_limited(
                &self,
                prefix: Option<&StorageKey>,
                start: Option<&StorageKey>,
                dir: SeekDirection,
                limit: usize,
            ) -> Vec<(StorageKey, StorageItem)> {
                let rows = self.inner.seek_limited(prefix, start, dir, limit);
                self.seek_rows_returned
                    .fetch_add(rows.len(), Ordering::Relaxed);
                rows
            }
        }

        impl WriteStore<Vec<u8>, Vec<u8>> for CountingStore {
            fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> neo_storage::StorageResult<()> {
                self.inner.put(key, value)
            }

            fn delete(&mut self, key: Vec<u8>) -> neo_storage::StorageResult<()> {
                self.inner.delete(key)
            }
        }

        impl Store for CountingStore {
            fn snapshot(&self) -> Arc<dyn neo_storage::persistence::StoreSnapshot> {
                self.inner.snapshot()
            }

            fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
                self.inner.on_new_snapshot(handler);
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let mut inner = MemoryStore::new();
        let seek_rows_returned = Arc::new(AtomicUsize::new(0));
        for i in 0u32..500 {
            let mut key = vec![0x01];
            key.extend_from_slice(&i.to_be_bytes());
            let mut raw = Vec::new();
            StorageKey::new(7, key).with_serialized_bytes(|b| raw.extend_from_slice(b));
            inner.put(raw, i.to_le_bytes().to_vec()).expect("put");
        }
        let counting: Arc<dyn Store> = Arc::new(CountingStore {
            inner,
            seek_rows_returned: Arc::clone(&seek_rows_returned),
        });
        let cache = StoreCache::new(counting);
        let snapshot = cache.data_cache_arc();

        // 1. Single `next()` fetches at most one page (64 rows), NOT all 500 keys.
        let mut iter = StorageIterator::new_lazy(
            Arc::clone(&snapshot),
            7,
            vec![0x01],
            None,
            SeekDirection::Forward,
            FindOptions::ValuesOnly,
        );
        assert!(iter.next());
        assert_eq!(
            iter.value(),
            StackItem::from_byte_string(0u32.to_le_bytes())
        );
        assert!(
            seek_rows_returned.load(Ordering::Relaxed) <= STORAGE_ITERATOR_MAX_PAGE_SIZE,
            "expected bounded first page, fetched {}",
            seek_rows_returned.load(Ordering::Relaxed)
        );
        iter.dispose();

        // 2. `FindWithStart(450)` pushes down to the cursor (inclusive) in Forward mode.
        seek_rows_returned.store(0, Ordering::Relaxed);
        let mut fwd = StorageIterator::new_lazy(
            Arc::clone(&snapshot),
            7,
            vec![0x01],
            Some([&[0x01][..], &450u32.to_be_bytes()[..]].concat()),
            SeekDirection::Forward,
            FindOptions::ValuesOnly,
        );
        assert!(fwd.next());
        assert_eq!(
            fwd.value(),
            StackItem::from_byte_string(450u32.to_le_bytes())
        );
        let mut count = 1usize;
        while fwd.next() {
            count += 1;
        }
        assert_eq!(count, 50);
        assert_eq!(seek_rows_returned.load(Ordering::Relaxed), 49);

        // 3. `FindWithStart(10)` pushes down inclusively in Backward mode.
        seek_rows_returned.store(0, Ordering::Relaxed);
        let mut bwd = StorageIterator::new_lazy(
            Arc::clone(&snapshot),
            7,
            vec![0x01],
            Some([&[0x01][..], &10u32.to_be_bytes()[..]].concat()),
            SeekDirection::Backward,
            FindOptions::ValuesOnly,
        );
        assert!(bwd.next());
        assert_eq!(
            bwd.value(),
            StackItem::from_byte_string(10u32.to_le_bytes())
        );
        let mut bwd_count = 1usize;
        while bwd.next() {
            bwd_count += 1;
        }
        assert_eq!(bwd_count, 11);
        assert_eq!(seek_rows_returned.load(Ordering::Relaxed), 10);

        // 4. Child `commit_parent` overlay (used by 100% of txs & CallFlags::ALL contract calls)
        // must STILL activate `PagedLiveCursor`, mask tombstones, and override parent values!
        let parent_arc = snapshot;
        let child = Arc::new(parent_arc.clone_cache_from_arc());
        assert!(child.can_stream_paged_seek());
        let deleted_key = StorageKey::new(7, {
            let mut k = vec![0x01];
            k.extend_from_slice(&1u32.to_be_bytes());
            k
        });
        let updated_key = StorageKey::new(7, {
            let mut k = vec![0x01];
            k.extend_from_slice(&2u32.to_be_bytes());
            k
        });
        child.delete(&deleted_key);
        child.update(updated_key, StorageItem::from_bytes(vec![0xFE, 0xCA]));
        seek_rows_returned.store(0, Ordering::Relaxed);
        let mut child_iter = StorageIterator::new_lazy(
            Arc::clone(&child),
            7,
            vec![0x01],
            None,
            SeekDirection::Forward,
            FindOptions::ValuesOnly,
        );
        assert!(child_iter.next());
        assert!(
            child_iter.paged.is_some(),
            "child overlay must stream via PagedLiveCursor instead of falling back to collect()"
        );
        assert_eq!(
            child_iter.value(),
            StackItem::from_byte_string(0u32.to_le_bytes())
        );
        assert!(
            seek_rows_returned.load(Ordering::Relaxed) <= STORAGE_ITERATOR_MAX_PAGE_SIZE,
            "child overlay first Next() fetched {} rows",
            seek_rows_returned.load(Ordering::Relaxed)
        );
        assert!(child_iter.next());
        assert_eq!(
            child_iter.value(),
            StackItem::from_byte_string([0xFE, 0xCA])
        );
    }

    #[test]
    fn child_overlay_iterator_isolates_parent_mutations_matching_cloned_cache() {
        use neo_storage::persistence::StoreCache;
        use neo_storage::persistence::providers::MemoryStore;

        let store: Arc<dyn neo_storage::persistence::Store> = Arc::new(MemoryStore::new());
        let cache = StoreCache::new(store);
        let parent = cache.data_cache_arc();
        let parent_key = StorageKey::new(9, vec![0x10, 0x01]);
        parent.add(parent_key.clone(), StorageItem::from_bytes(b"v1".to_vec()));

        let child = Arc::new(parent.clone_cache_from_arc());
        let child_key = StorageKey::new(9, vec![0x10, 0x02]);
        child.add(child_key.clone(), StorageItem::from_bytes(b"w1".to_vec()));

        let mut iter = StorageIterator::new_lazy(
            Arc::clone(&child),
            9,
            vec![0x10],
            None,
            SeekDirection::Forward,
            FindOptions::ValuesOnly,
        );
        assert!(iter.next());
        assert!(iter.paged.is_some());
        assert_eq!(iter.value(), StackItem::from_byte_string(b"v1"));

        // Mutating parent AFTER child Seek must NOT leak into child iterator (C# `value.Clone()`).
        parent.update(parent_key, StorageItem::from_bytes(b"v2".to_vec()));
        assert_eq!(iter.value(), StackItem::from_byte_string(b"v1"));

        // Mutating child's own key MUST stay live for child's iterator.
        assert!(iter.next());
        assert_eq!(iter.value(), StackItem::from_byte_string(b"w1"));
        child.update(child_key, StorageItem::from_bytes(b"w2".to_vec()));
        assert_eq!(iter.value(), StackItem::from_byte_string(b"w2"));
    }
}
