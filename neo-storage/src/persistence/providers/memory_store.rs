use super::memory_snapshot::MemorySnapshot;
use crate::impl_default_via_new;
use crate::persistence::{
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    seek_direction::SeekDirection,
    store::{OnNewSnapshotDelegate, SnapshotHandlers, Store},
    store_snapshot::StoreSnapshot,
    write_store::WriteStore,
};
use crate::types::{StorageItem, storage_key::StorageKey};
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Shared immutable map used by snapshots. Writes take a copy-on-write path
/// only when a snapshot still holds the previous map.
type SharedMap = Arc<BTreeMap<Vec<u8>, Vec<u8>>>;

/// Exclusive byte upper bound for keys strictly past `prefix`.
pub(crate) fn prefix_exclusive_upper(prefix: &[u8]) -> Bound<Vec<u8>> {
    prefix
        .iter()
        .rposition(|byte| *byte != u8::MAX)
        .map_or(Bound::Unbounded, |index| {
            let mut upper = prefix[..=index].to_vec();
            upper[index] = upper[index].saturating_add(1);
            Bound::Excluded(upper)
        })
}

/// Bounds for a byte-prefix range in a `BTreeMap`.
pub(crate) fn prefix_bounds(prefix: &[u8]) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    (
        Bound::Included(prefix.to_vec()),
        prefix_exclusive_upper(prefix),
    )
}

/// Range bounds `[key_prefix, min(prefix_upper(key_prefix), prefix_upper(upper_bound_prefix)))`
/// for bounded reverse scans. Returns `None` when the half-open interval is empty
/// (e.g., when `upper_bound_prefix < key_prefix`).
pub(crate) fn bounded_reverse_range(
    key_prefix: Option<&[u8]>,
    upper_bound_prefix: &[u8],
) -> Option<(Bound<Vec<u8>>, Bound<Vec<u8>>)> {
    let lower = key_prefix.map_or(Bound::Unbounded, |prefix| Bound::Included(prefix.to_vec()));
    let prefix_upper = key_prefix.map_or(Bound::Unbounded, prefix_exclusive_upper);
    let target_upper = prefix_exclusive_upper(upper_bound_prefix);
    let upper = match (prefix_upper, target_upper) {
        (Bound::Excluded(a), Bound::Excluded(b)) => Bound::Excluded(a.min(b)),
        (Bound::Excluded(a), Bound::Unbounded) => Bound::Excluded(a),
        (Bound::Unbounded, Bound::Excluded(b)) => Bound::Excluded(b),
        _ => Bound::Unbounded,
    };
    if let (Bound::Included(lower_bytes), Bound::Excluded(upper_bytes)) = (&lower, &upper)
        && upper_bytes <= lower_bytes
    {
        return None;
    }
    Some((lower, upper))
}

/// An in-memory Store implementation that uses BTreeMap as the underlying storage.
pub struct MemoryStore {
    inner_data: Arc<RwLock<SharedMap>>,
    snapshot_handlers: SnapshotHandlers,
    /// Monotonic commit version shared by every clone and snapshot of this store.
    generation: Arc<AtomicU64>,
}

impl std::fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryStore")
            .field("entries", &self.inner_data.try_read().map(|map| map.len()))
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl MemoryStore {
    /// Creates a new MemoryStore.
    pub fn new() -> Self {
        Self {
            inner_data: Arc::new(RwLock::new(Arc::new(BTreeMap::new()))),
            snapshot_handlers: SnapshotHandlers::default(),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Resets the store, clearing all data.
    pub fn reset(&self) {
        *self.inner_data.write() = Arc::new(BTreeMap::new());
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

impl_default_via_new!(MemoryStore);

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for MemoryStore {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.inner_data.read().get(key).cloned()
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let data = self.inner_data.read();

        // Use the BTreeMap range for the prefix instead of scanning the whole
        // store. This keeps prefix scans proportional to the matching range.
        let mut entries: Vec<_> = match key_prefix {
            Some(prefix) => {
                let (start, end) = prefix_bounds(prefix);
                data.range((start, end))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            }
            None => data.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        };

        if direction == SeekDirection::Backward {
            entries.reverse();
        }

        Box::new(entries.into_iter())
    }

    fn find_backward_from(
        &self,
        key_prefix: Option<&Vec<u8>>,
        upper_bound_prefix: &Vec<u8>,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let Some((lower, upper)) =
            bounded_reverse_range(key_prefix.map(Vec::as_slice), upper_bound_prefix.as_slice())
        else {
            return Box::new(std::iter::empty());
        };
        let data = self.inner_data.read();
        let entries: Vec<_> = data
            .range((lower, upper))
            .rev()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Box::new(entries.into_iter())
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for MemoryStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        key.with_serialized_bytes(|raw_key| {
            self.inner_data
                .read()
                .get(raw_key)
                .cloned()
                .map(StorageItem::from_bytes)
        })
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let data = self.inner_data.read();
        let prefix_bytes = key_prefix.map(crate::types::storage_key::StorageKey::to_array);

        let mut entries: Vec<_> = data
            .iter()
            .filter(|(key, _)| {
                if let Some(prefix) = prefix_bytes.as_ref() {
                    key.starts_with(prefix)
                } else {
                    true
                }
            })
            .map(|(key, value)| {
                (
                    StorageKey::from_bytes(key),
                    StorageItem::from_bytes(value.clone()),
                )
            })
            .collect();

        if direction == SeekDirection::Backward {
            entries.reverse();
        }

        Box::new(entries.into_iter())
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for MemoryStore {
    fn delete(&mut self, key: Vec<u8>) -> crate::error::StorageResult<()> {
        let mut guard = self.inner_data.write();
        Arc::make_mut(&mut guard).remove(&key);
        drop(guard);
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> crate::error::StorageResult<()> {
        let mut guard = self.inner_data.write();
        Arc::make_mut(&mut guard).insert(key, value);
        drop(guard);
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

impl ReadOnlyStore for MemoryStore {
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

        let data = self.inner_data.read();
        let prefix_bytes = key_prefix.map(StorageKey::to_array);
        let start_bytes = start.map(StorageKey::to_array);

        let (prefix_lower, prefix_upper) = prefix_bytes
            .as_deref()
            .map_or((Bound::Unbounded, Bound::Unbounded), prefix_bounds);
        let (lower, upper) = match direction {
            SeekDirection::Forward => {
                let lower = match (prefix_lower, start_bytes) {
                    (Bound::Included(p), Some(cursor)) if cursor.as_slice() < p.as_slice() => {
                        Bound::Included(p)
                    }
                    (_, Some(cursor)) => Bound::Excluded(cursor),
                    (bound, None) => bound,
                };
                (lower, prefix_upper)
            }
            SeekDirection::Backward => {
                let upper = match (prefix_upper, start_bytes) {
                    (Bound::Excluded(u), Some(cursor)) if u.as_slice() <= cursor.as_slice() => {
                        Bound::Excluded(u)
                    }
                    (_, Some(cursor)) => Bound::Excluded(cursor),
                    (bound, None) => bound,
                };
                (prefix_lower, upper)
            }
        };

        let is_empty_range = match (&lower, &upper) {
            (Bound::Included(l), Bound::Excluded(u)) => u.as_slice() <= l.as_slice(),
            (Bound::Excluded(l), Bound::Excluded(u)) => u.as_slice() <= l.as_slice(),
            (Bound::Included(l), Bound::Included(u)) => u.as_slice() < l.as_slice(),
            (Bound::Excluded(l), Bound::Included(u)) => u.as_slice() <= l.as_slice(),
            _ => false,
        };
        if is_empty_range {
            return Vec::new();
        }

        let range = data.range((lower, upper));
        match direction {
            SeekDirection::Forward => range
                .take(limit)
                .map(|(key, value)| {
                    (
                        StorageKey::from_bytes(key),
                        StorageItem::from_bytes(value.clone()),
                    )
                })
                .collect(),
            SeekDirection::Backward => range
                .rev()
                .take(limit)
                .map(|(key, value)| {
                    (
                        StorageKey::from_bytes(key),
                        StorageItem::from_bytes(value.clone()),
                    )
                })
                .collect(),
        }
    }
}

impl Store for MemoryStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        let snapshot = Arc::new(MemorySnapshot::new(
            Arc::new(self.clone()),
            Arc::clone(&self.inner_data.read()),
        ));

        // Trigger event
        self.snapshot_handlers.trigger(self, snapshot.clone());

        snapshot
    }

    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
        self.snapshot_handlers.register(handler);
    }

    fn state_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Clone for MemoryStore {
    fn clone(&self) -> Self {
        Self {
            inner_data: self.inner_data.clone(),
            snapshot_handlers: SnapshotHandlers::default(),
            generation: Arc::clone(&self.generation),
        }
    }
}

impl MemoryStore {
    /// Applies a batch of write operations to the underlying store.
    pub fn apply_batch(&self, batch: &std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
        {
            let mut guard = self.inner_data.write();
            let data = Arc::make_mut(&mut guard);
            for (key, value) in batch {
                match value {
                    Some(v) => {
                        data.insert(key.clone(), v.clone());
                    }
                    None => {
                        data.remove(key);
                    }
                }
            }
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::{ReadOnlyStoreGeneric, Store, StoreSnapshot};

    #[test]
    fn prefix_find_uses_range_and_preserves_order() {
        let mut store = MemoryStore::new();
        for key in [vec![1u8], vec![1, 2], vec![2]] {
            store.put(key.clone(), key).unwrap();
        }

        let forward: Vec<_> = store.find(Some(&vec![1]), SeekDirection::Forward).collect();
        assert_eq!(forward, vec![(vec![1], vec![1]), (vec![1, 2], vec![1, 2])]);

        let backward: Vec<_> = store
            .find(Some(&vec![1]), SeekDirection::Backward)
            .collect();
        assert_eq!(backward, vec![(vec![1, 2], vec![1, 2]), (vec![1], vec![1])]);
    }

    #[test]
    fn snapshot_isolated_from_later_store_writes() {
        let mut store = MemoryStore::new();
        store.put(vec![1], vec![1]).unwrap();
        let snapshot: Arc<dyn StoreSnapshot> = store.snapshot();
        store.put(vec![2], vec![2]).unwrap();

        assert_eq!(snapshot.try_get(&vec![1]), Some(vec![1]));
        assert_eq!(snapshot.try_get(&vec![2]), None);
    }

    #[test]
    fn find_backward_from_starts_at_upper_bound_prefix() {
        let mut store = MemoryStore::new();
        for n in 0u8..50 {
            store.put(vec![0x01, n], vec![n]).unwrap();
        }
        let limited: Vec<u8> = store
            .find_backward_from(Some(&vec![0x01]), &vec![0x01, 20])
            .take(4)
            .map(|(k, _)| k[1])
            .collect();
        assert_eq!(limited, vec![20, 19, 18, 17]);

        let snap = store.snapshot();
        let snap_limited: Vec<u8> = snap
            .find_backward_from(Some(&vec![0x01]), &vec![0x01, 20])
            .take(4)
            .map(|(k, _)| k[1])
            .collect();
        assert_eq!(snap_limited, vec![20, 19, 18, 17]);

        // Inverted bounds (upper_bound_prefix < key_prefix) must return empty without panicking.
        assert_eq!(
            store
                .find_backward_from(Some(&vec![0x05]), &vec![0x01])
                .count(),
            0
        );
        assert_eq!(
            snap.find_backward_from(Some(&vec![0x05]), &vec![0x01])
                .count(),
            0
        );
    }
}
