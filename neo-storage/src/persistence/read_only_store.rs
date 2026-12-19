use crate::types::SeekDirection;
use crate::types::{StorageItem, StorageKey};

/// This interface provides methods to read from the database.
pub trait ReadOnlyStore: ReadOnlyStoreGeneric<StorageKey, StorageItem> {
    /// Fallible counterpart of [`ReadOnlyStoreGeneric::try_get`] so callers
    /// outside consensus execution can surface backend read-txn failures instead
    /// of panicking.
    fn try_get_checked(
        &self,
        key: &StorageKey,
    ) -> crate::error::StorageResult<Option<StorageItem>> {
        Ok(self.try_get(key))
    }

    /// Scans at most `limit` entries inside one key namespace.
    ///
    /// `key_prefix` bounds the namespace: iteration stops as soon as a key stops
    /// matching it, so a scan can never cross a contract boundary. `start` is an
    /// exclusive cursor: a [`SeekDirection::Forward`] scan returns only keys
    /// greater than `start`, a [`SeekDirection::Backward`] scan only keys less
    /// than it.
    ///
    /// This is the bounded counterpart of [`ReadOnlyStoreGeneric::find`].
    /// Speculative readers must never force a backend to materialise an
    /// unbounded prefix range that an outer `take` then discards, so backends
    /// that build their scan results eagerly override this method and stop at
    /// the source. The default implementation walks [`ReadOnlyStoreGeneric::find`]
    /// and stops at `limit`.
    fn seek_limited(
        &self,
        key_prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Vec<(StorageKey, StorageItem)> {
        if limit == 0 {
            return Vec::new();
        }

        let prefix_bytes = key_prefix.map(|key| key.as_bytes().into_owned());
        let mut entries = Vec::new();
        for (key, item) in self.find(key_prefix, direction) {
            if let Some(prefix) = prefix_bytes.as_deref()
                && !key.as_bytes().starts_with(prefix)
            {
                break;
            }
            if let Some(start) = start {
                let ord = key.compare_serialized(start);
                let ordered = match direction {
                    SeekDirection::Forward => ord != std::cmp::Ordering::Greater,
                    SeekDirection::Backward => ord != std::cmp::Ordering::Less,
                };
                if ordered {
                    continue;
                }
            }
            entries.push((key, item));
            if entries.len() == limit {
                break;
            }
        }
        entries
    }
}

/// This interface provides methods to read from the database (generic version).
pub trait ReadOnlyStoreGeneric<TKey, TValue>
where
    TKey: Clone,
    TValue: Clone,
{
    /// Reads a specified entry from the database.
    /// Returns the data of the entry, or None if it doesn't exist.
    fn try_get(&self, key: &TKey) -> Option<TValue>;

    /// Reads a batch of entries in caller order, returning `None` for missing keys.
    ///
    /// Backends with native batched lookup support (such as RocksDB `multi_get`)
    /// override this to coalesce I/O across keys.
    fn try_multi_get(&self, keys: &[TKey]) -> Vec<Option<TValue>> {
        keys.iter().map(|key| self.try_get(key)).collect()
    }

    /// Determines whether the database contains the specified entry.
    fn contains(&self, key: &TKey) -> bool {
        self.try_get(key).is_some()
    }

    /// Finds the entries starting with the specified prefix.
    fn find(
        &self,
        key_prefix: Option<&TKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (TKey, TValue)> + '_>;

    /// Finds entries starting with `key_prefix` (if given) whose byte keys do
    /// not exceed `upper_bound_prefix` (inclusive of any key that starts with
    /// `upper_bound_prefix`), scanning in reverse order.
    ///
    /// Backends that support ordered range seeks override this so callers like
    /// [`crate`] range scans begin directly at the upper bound in O(log N)
    /// instead of skipping newer keys outside the window.
    fn find_backward_from(
        &self,
        key_prefix: Option<&TKey>,
        _upper_bound_prefix: &TKey,
    ) -> Box<dyn Iterator<Item = (TKey, TValue)> + '_> {
        self.find(key_prefix, SeekDirection::Backward)
    }

    /// Finds the entries starting with the specified prefix, skipping the
    /// first `skip` entries in seek order.
    ///
    /// Mirrors C# v3.11.2 `IReadOnlyStore.Find(keyPrefix, direction, skip)`.
    /// A `skip` beyond the matching range yields an empty iterator; `usize`
    /// enforces the non-negative argument validated by the C# version.
    fn find_with_skip<'a>(
        &'a self,
        key_prefix: Option<&TKey>,
        direction: SeekDirection,
        skip: usize,
    ) -> Box<dyn Iterator<Item = (TKey, TValue)> + 'a>
    where
        TKey: 'a,
        TValue: 'a,
    {
        Box::new(self.find(key_prefix, direction).skip(skip))
    }

    /// Gets the entry with the specified key, returning `None` if absent.
    fn get(&self, key: &TKey) -> Option<TValue> {
        self.try_get(key)
    }

    /// Stable identity of the backing store.
    ///
    /// Two views over the same store return the same value; `0` means the
    /// identity is unknown (in-memory caches, test doubles). Only memoization
    /// across calls should rely on it, and only after re-checking state.
    fn store_token(&self) -> usize {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct SerializedMapStore(BTreeMap<Vec<u8>, Vec<u8>>);

    impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for SerializedMapStore {
        fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
            self.0
                .get(&key.to_array())
                .map(|v| StorageItem::from_bytes(v.clone()))
        }

        fn find(
            &self,
            key_prefix: Option<&StorageKey>,
            direction: SeekDirection,
        ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
            let prefix = key_prefix.map(StorageKey::to_array);
            let rows: Vec<_> = self
                .0
                .iter()
                .filter(|(k, _)| prefix.as_deref().is_none_or(|p| k.starts_with(p)))
                .map(|(k, v)| {
                    (
                        StorageKey::from_bytes(k),
                        StorageItem::from_bytes(v.clone()),
                    )
                })
                .collect();
            match direction {
                SeekDirection::Forward => Box::new(rows.into_iter()),
                SeekDirection::Backward => Box::new(rows.into_iter().rev()),
            }
        }
    }

    impl ReadOnlyStore for SerializedMapStore {}

    #[test]
    fn default_seek_limited_orders_signed_contract_ids_by_serialized_bytes() {
        let mut map = BTreeMap::new();
        let pos = StorageKey::new(5, b"pos".to_vec());
        let neg = StorageKey::new(-1, b"neg".to_vec());
        map.insert(pos.to_array(), b"p".to_vec());
        map.insert(neg.to_array(), b"n".to_vec());
        let store = SerializedMapStore(map);

        // Numeric Ord has `-1 < 5`, but serialized LE bytes have `[0x05..] < [0xFF..]`.
        let fwd: Vec<_> = store
            .seek_limited(None, Some(&pos), SeekDirection::Forward, 10)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(fwd, vec![neg.clone()]);

        let bwd: Vec<_> = store
            .seek_limited(None, Some(&neg), SeekDirection::Backward, 10)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(bwd, vec![pos]);
    }
}
