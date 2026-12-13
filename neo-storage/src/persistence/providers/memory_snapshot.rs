use super::memory_store::{MemoryStore, bounded_reverse_range, prefix_bounds};
use crate::persistence::{
    read_only_store::ReadOnlyStoreGeneric, seek_direction::SeekDirection, store::Store,
    store_snapshot::StoreSnapshot, write_store::WriteStore,
};
use parking_lot::RwLock;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

/// On-chain write operations on a snapshot cannot be concurrent.
type WriteBatch = Arc<RwLock<BTreeMap<Vec<u8>, Option<Vec<u8>>>>>;

/// Point-in-time writable snapshot over a [`MemoryStore`].
pub struct MemorySnapshot {
    store: Arc<dyn Store>,
    immutable_data: Arc<BTreeMap<Vec<u8>, Vec<u8>>>,
    write_batch: WriteBatch,
}

impl std::fmt::Debug for MemorySnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemorySnapshot")
            .field("immutable_entries", &self.immutable_data.len())
            .field(
                "pending_writes",
                &self.write_batch.try_read().map(|batch| batch.len()),
            )
            .finish_non_exhaustive()
    }
}

impl MemorySnapshot {
    /// Creates a new MemorySnapshot from a shared immutable map.
    pub fn new(store: Arc<dyn Store>, inner_data: Arc<BTreeMap<Vec<u8>, Vec<u8>>>) -> Self {
        Self {
            store,
            immutable_data: inner_data,
            write_batch: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    /// Gets the number of items in the write batch.
    pub fn write_batch_length(&self) -> usize {
        self.write_batch.read().len()
    }
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for MemorySnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        // Check write batch first
        if let Some(batch_value) = self.write_batch.read().get(key) {
            return batch_value.clone();
        }
        // Then check immutable data
        self.immutable_data.get(key).cloned()
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let batch = self.write_batch.read();

        // Collect keys from the immutable prefix range and overlay only the
        // matching write-batch keys. This avoids cloning the entire store for
        // every prefix scan.
        let mut keys = BTreeSet::new();
        match key_prefix {
            Some(prefix) => {
                let (start, end) = prefix_bounds(prefix);
                for (key, _) in self.immutable_data.range((start, end)) {
                    keys.insert(key.clone());
                }
            }
            None => keys.extend(self.immutable_data.keys().cloned()),
        }
        for key in batch.keys() {
            if key_prefix.is_none_or(|prefix| key.starts_with(prefix)) {
                keys.insert(key.clone());
            }
        }

        let mut entries = Vec::with_capacity(keys.len());
        for key in keys {
            let value = match batch.get(&key) {
                Some(Some(value)) => Some(value.clone()),
                Some(None) => None,
                None => self.immutable_data.get(&key).cloned(),
            };
            if let Some(value) = value {
                entries.push((key, value));
            }
        }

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
        let batch = self.write_batch.read();

        let mut keys = BTreeSet::new();
        for (key, _) in self.immutable_data.range((lower.clone(), upper.clone())) {
            keys.insert(key.clone());
        }
        for (key, _) in batch.range((lower, upper)) {
            keys.insert(key.clone());
        }

        let mut entries = Vec::with_capacity(keys.len());
        for key in keys.into_iter().rev() {
            let value = match batch.get(&key) {
                Some(Some(value)) => Some(value.clone()),
                Some(None) => None,
                None => self.immutable_data.get(&key).cloned(),
            };
            if let Some(value) = value {
                entries.push((key, value));
            }
        }

        Box::new(entries.into_iter())
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for MemorySnapshot {
    fn delete(&mut self, key: Vec<u8>) -> crate::error::StorageResult<()> {
        self.write_batch.write().insert(key, None);
        Ok(())
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> crate::error::StorageResult<()> {
        self.write_batch.write().insert(key, Some(value));
        Ok(())
    }
}

impl StoreSnapshot for MemorySnapshot {
    fn try_get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(batch_value) = self.write_batch.read().get(key) {
            return batch_value.clone();
        }
        self.immutable_data.get(key).cloned()
    }

    fn seek_limited_bytes(
        &self,
        key_prefix: Option<&[u8]>,
        start: Option<&[u8]>,
        direction: SeekDirection,
        limit: usize,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        if limit == 0 {
            return Vec::new();
        }

        let (prefix_lower, prefix_upper) =
            key_prefix.map_or((Bound::Unbounded, Bound::Unbounded), prefix_bounds);
        let (lower, upper) = match direction {
            SeekDirection::Forward => {
                let lower = match (prefix_lower, start) {
                    (Bound::Included(p), Some(cursor)) if cursor < p.as_slice() => {
                        Bound::Included(p)
                    }
                    (_, Some(cursor)) => Bound::Excluded(cursor.to_vec()),
                    (bound, None) => bound,
                };
                (lower, prefix_upper)
            }
            SeekDirection::Backward => {
                let upper = match (prefix_upper, start) {
                    (Bound::Excluded(u), Some(cursor)) if u.as_slice() <= cursor => {
                        Bound::Excluded(u)
                    }
                    (_, Some(cursor)) => Bound::Excluded(cursor.to_vec()),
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

        let batch = self.write_batch.read();
        if batch.is_empty() {
            let range = self.immutable_data.range((lower, upper));
            return match direction {
                SeekDirection::Forward => range
                    .take(limit)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                SeekDirection::Backward => range
                    .rev()
                    .take(limit)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            };
        }

        // Two-way ordered merge over `immutable_data` and `batch`, stopping as
        // soon as `limit` non-deleted entries are collected.
        let mut imm_iter: Box<dyn Iterator<Item = (&Vec<u8>, &Vec<u8>)>> = match direction {
            SeekDirection::Forward => {
                Box::new(self.immutable_data.range((lower.clone(), upper.clone())))
            }
            SeekDirection::Backward => Box::new(
                self.immutable_data
                    .range((lower.clone(), upper.clone()))
                    .rev(),
            ),
        };
        let mut batch_iter: Box<dyn Iterator<Item = (&Vec<u8>, &Option<Vec<u8>>)>> = match direction
        {
            SeekDirection::Forward => Box::new(batch.range((lower, upper))),
            SeekDirection::Backward => Box::new(batch.range((lower, upper)).rev()),
        };

        let mut next_imm = imm_iter.next();
        let mut next_batch = batch_iter.next();
        let mut entries = Vec::with_capacity(limit.min(64));

        let precedes = |a: &[u8], b: &[u8]| match direction {
            SeekDirection::Forward => a.cmp(b),
            SeekDirection::Backward => b.cmp(a),
        };

        while entries.len() < limit {
            match (next_imm, next_batch) {
                (Some((ik, iv)), Some((bk, bv))) => match precedes(ik.as_slice(), bk.as_slice()) {
                    Ordering::Less => {
                        entries.push((ik.clone(), iv.clone()));
                        next_imm = imm_iter.next();
                    }
                    Ordering::Greater => {
                        if let Some(val) = bv {
                            entries.push((bk.clone(), val.clone()));
                        }
                        next_batch = batch_iter.next();
                    }
                    Ordering::Equal => {
                        if let Some(val) = bv {
                            entries.push((bk.clone(), val.clone()));
                        }
                        next_imm = imm_iter.next();
                        next_batch = batch_iter.next();
                    }
                },
                (Some((ik, iv)), None) => {
                    entries.push((ik.clone(), iv.clone()));
                    next_imm = imm_iter.next();
                }
                (None, Some((bk, bv))) => {
                    if let Some(val) = bv {
                        entries.push((bk.clone(), val.clone()));
                    }
                    next_batch = batch_iter.next();
                }
                (None, None) => break,
            }
        }

        entries
    }

    fn store(&self) -> Arc<dyn Store> {
        self.store.clone()
    }

    fn try_commit(&mut self) -> crate::persistence::store_snapshot::SnapshotCommitResult {
        {
            // Apply write batch to the store
            let batch = self.write_batch.read();
            // If the underlying store is a MemoryStore, apply batch directly.
            if let Some(mem) = self.store.as_any().downcast_ref::<MemoryStore>() {
                mem.apply_batch(&batch);
            }
            // drop read guard before acquiring write lock
        }

        // Clear the write batch
        self.write_batch.write().clear();

        Ok(())
    }
}
