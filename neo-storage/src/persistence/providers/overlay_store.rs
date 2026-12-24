//! Lightweight in-memory overlay and delta-recording stores for isolated
//! parallel range replay.
//!
//! - [`RangeOverlayStore`]: layers a mutable in-memory write/tombstone map on top
//!   of an immutable pinned [`StoreSnapshot`] (such as an MDBX read-only snapshot).
//!   Reads and lazy ordered scans merge the overlay over the base snapshot without
//!   copying the base database. Returns `store_token() == 0` so process-wide
//!   MVCC-epoch caches never bleed across concurrent replay workers.
//! - [`DeltaRecordingStore`]: records coalesced `put`/`delete` deltas in a sorted
//!   `BTreeMap<Vec<u8>, Option<Vec<u8>>>` for last-writer-wins indexers (such as
//!   `TokensTracker`) so completed ranges can be committed in strict height order.

use super::memory_store::{bounded_reverse_range, prefix_bounds};
use crate::error::StorageResult;
use crate::persistence::{
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    store::{OnNewSnapshotDelegate, Store},
    store_snapshot::{SnapshotCommitResult, StoreSnapshot},
    write_store::WriteStore,
};
use crate::types::{SeekDirection, StorageItem, StorageKey};
use parking_lot::RwLock;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// Lazy two-way merge iterator layering an in-memory overlay (`Some(val)` puts
/// and `None` tombstones) over a base sorted iterator in either direction.
struct MergeOverlayIter<'a> {
    base: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + 'a>,
    overlay: std::vec::IntoIter<(Vec<u8>, Option<Vec<u8>>)>,
    next_base: Option<(Vec<u8>, Vec<u8>)>,
    next_overlay: Option<(Vec<u8>, Option<Vec<u8>>)>,
    direction: SeekDirection,
}

impl<'a> MergeOverlayIter<'a> {
    fn new(
        mut base: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + 'a>,
        mut overlay: std::vec::IntoIter<(Vec<u8>, Option<Vec<u8>>)>,
        direction: SeekDirection,
    ) -> Self {
        let next_base = base.next();
        let next_overlay = overlay.next();
        Self {
            base,
            overlay,
            next_base,
            next_overlay,
            direction,
        }
    }

    #[inline]
    fn cmp_keys(&self, a: &[u8], b: &[u8]) -> Ordering {
        match self.direction {
            SeekDirection::Forward => a.cmp(b),
            SeekDirection::Backward => b.cmp(a),
        }
    }
}

impl Iterator for MergeOverlayIter<'_> {
    type Item = (Vec<u8>, Vec<u8>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match (&self.next_overlay, &self.next_base) {
                (Some((ok, _)), Some((bk, _))) => match self.cmp_keys(ok, bk) {
                    Ordering::Less => {
                        let (k, v) = self.next_overlay.take().expect("overlay present");
                        self.next_overlay = self.overlay.next();
                        if let Some(val) = v {
                            return Some((k, val));
                        }
                    }
                    Ordering::Greater => {
                        let pair = self.next_base.take().expect("base present");
                        self.next_base = self.base.next();
                        return Some(pair);
                    }
                    Ordering::Equal => {
                        let (k, v) = self.next_overlay.take().expect("overlay present");
                        self.next_overlay = self.overlay.next();
                        self.next_base = self.base.next();
                        if let Some(val) = v {
                            return Some((k, val));
                        }
                    }
                },
                (Some(_), None) => {
                    let (k, v) = self.next_overlay.take().expect("overlay present");
                    self.next_overlay = self.overlay.next();
                    if let Some(val) = v {
                        return Some((k, val));
                    }
                }
                (None, Some(_)) => {
                    let pair = self.next_base.take().expect("base present");
                    self.next_base = self.base.next();
                    return Some(pair);
                }
                (None, None) => return None,
            }
        }
    }
}

fn collect_overlay_entries(
    overlay: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    key_prefix: Option<&[u8]>,
    direction: SeekDirection,
) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    match key_prefix {
        Some(prefix) => {
            let (start, end) = prefix_bounds(prefix);
            let range = overlay.range((start, end));
            match direction {
                SeekDirection::Forward => range.map(|(k, v)| (k.clone(), v.clone())).collect(),
                SeekDirection::Backward => {
                    range.rev().map(|(k, v)| (k.clone(), v.clone())).collect()
                }
            }
        }
        None => match direction {
            SeekDirection::Forward => overlay
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            SeekDirection::Backward => overlay
                .iter()
                .rev()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        },
    }
}

fn collect_overlay_entries_backward_from(
    overlay: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    key_prefix: Option<&[u8]>,
    upper_bound_prefix: &[u8],
) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let Some((lower, upper)) = bounded_reverse_range(key_prefix, upper_bound_prefix) else {
        return Vec::new();
    };
    overlay
        .range((lower, upper))
        .rev()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Mutable in-memory store layered on top of a pinned read-only [`StoreSnapshot`].
///
/// Designed for isolated single-worker block-range replay: commits update only
/// the private in-memory `overlay` map and never touch the underlying physical
/// database. Dropping the store releases the pinned base snapshot.
#[derive(Clone)]
pub struct RangeOverlayStore {
    base: Arc<dyn StoreSnapshot>,
    overlay: Arc<RwLock<BTreeMap<Vec<u8>, Option<Vec<u8>>>>>,
    generation: Arc<AtomicU64>,
}

impl std::fmt::Debug for RangeOverlayStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RangeOverlayStore")
            .field("overlay_entries", &self.overlay.try_read().map(|m| m.len()))
            .field("generation", &self.generation.load(AtomicOrdering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl RangeOverlayStore {
    /// Creates an isolated overlay backed by `base`.
    #[must_use]
    pub fn new(base: Arc<dyn StoreSnapshot>) -> Self {
        Self {
            base,
            overlay: Arc::new(RwLock::new(BTreeMap::new())),
            generation: Arc::new(AtomicU64::new(1)),
        }
    }

    fn get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(entry) = self.overlay.read().get(key) {
            return entry.clone();
        }
        self.base.try_get_bytes(key)
    }

    fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        {
            let guard = self.overlay.read();
            if let Some(entry) = guard.get(key) {
                return match entry.as_deref() {
                    Some(bytes) => {
                        visitor(bytes);
                        true
                    }
                    None => false,
                };
            }
        }
        self.base.with_raw_value_bytes(key, visitor)
    }

    fn merge_find<'a>(
        &'a self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + 'a> {
        let overlay_entries = {
            let guard = self.overlay.read();
            collect_overlay_entries(&guard, key_prefix.map(Vec::as_slice), direction)
        };
        let base_iter = self.base.find(key_prefix, direction);
        if overlay_entries.is_empty() {
            return base_iter;
        }
        Box::new(MergeOverlayIter::new(
            base_iter,
            overlay_entries.into_iter(),
            direction,
        ))
    }

    fn merge_find_backward_from<'a>(
        &'a self,
        key_prefix: Option<&Vec<u8>>,
        upper_bound_prefix: &Vec<u8>,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + 'a> {
        let overlay_entries = {
            let guard = self.overlay.read();
            collect_overlay_entries_backward_from(
                &guard,
                key_prefix.map(Vec::as_slice),
                upper_bound_prefix.as_slice(),
            )
        };
        let base_iter = self.base.find_backward_from(key_prefix, upper_bound_prefix);
        if overlay_entries.is_empty() {
            return base_iter;
        }
        Box::new(MergeOverlayIter::new(
            base_iter,
            overlay_entries.into_iter(),
            SeekDirection::Backward,
        ))
    }
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for RangeOverlayStore {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.get_bytes(key.as_slice())
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        self.merge_find(key_prefix, direction)
    }

    fn find_backward_from(
        &self,
        key_prefix: Option<&Vec<u8>>,
        upper_bound_prefix: &Vec<u8>,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        self.merge_find_backward_from(key_prefix, upper_bound_prefix)
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for RangeOverlayStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        key.with_serialized_bytes(|raw| self.get_bytes(raw).map(StorageItem::from_bytes))
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(StorageKey::to_array);
        let overlay_entries = {
            let guard = self.overlay.read();
            collect_overlay_entries(&guard, prefix_bytes.as_deref(), direction)
        };
        let base_iter = self.base.find(prefix_bytes.as_ref(), direction);
        let merged: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> =
            if overlay_entries.is_empty() {
                base_iter
            } else {
                Box::new(MergeOverlayIter::new(
                    base_iter,
                    overlay_entries.into_iter(),
                    direction,
                ))
            };
        Box::new(merged.map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v))))
    }

    fn find_backward_from(
        &self,
        key_prefix: Option<&StorageKey>,
        upper_bound_prefix: &StorageKey,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(StorageKey::to_array);
        let upper_bytes = upper_bound_prefix.to_array();
        let overlay_entries = {
            let guard = self.overlay.read();
            collect_overlay_entries_backward_from(&guard, prefix_bytes.as_deref(), &upper_bytes)
        };
        let base_iter = self
            .base
            .find_backward_from(prefix_bytes.as_ref(), &upper_bytes);
        let merged: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> =
            if overlay_entries.is_empty() {
                base_iter
            } else {
                Box::new(MergeOverlayIter::new(
                    base_iter,
                    overlay_entries.into_iter(),
                    SeekDirection::Backward,
                ))
            };
        Box::new(merged.map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v))))
    }
}

impl ReadOnlyStore for RangeOverlayStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for RangeOverlayStore {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.overlay.write().insert(key, Some(value));
        self.generation.fetch_add(1, AtomicOrdering::AcqRel);
        Ok(())
    }

    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.overlay.write().insert(key, None);
        self.generation.fetch_add(1, AtomicOrdering::AcqRel);
        Ok(())
    }
}

impl Store for RangeOverlayStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        Arc::new(RangeOverlaySnapshot {
            store: self.clone(),
            staged: RwLock::new(BTreeMap::new()),
        })
    }

    fn with_raw_value_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        self.with_bytes(key, visitor)
    }

    fn on_new_snapshot(&self, _handler: OnNewSnapshotDelegate) {}

    fn state_generation(&self) -> u64 {
        self.generation.load(AtomicOrdering::Acquire)
    }

    fn is_in_memory(&self) -> bool {
        true
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct RangeOverlaySnapshot {
    store: RangeOverlayStore,
    staged: RwLock<BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for RangeOverlaySnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.try_get_bytes(key.as_slice())
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let staged_entries = {
            let guard = self.staged.read();
            collect_overlay_entries(&guard, key_prefix.map(Vec::as_slice), direction)
        };
        let parent_iter = self.store.merge_find(key_prefix, direction);
        if staged_entries.is_empty() {
            return parent_iter;
        }
        Box::new(MergeOverlayIter::new(
            parent_iter,
            staged_entries.into_iter(),
            direction,
        ))
    }

    fn find_backward_from(
        &self,
        key_prefix: Option<&Vec<u8>>,
        upper_bound_prefix: &Vec<u8>,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let staged_entries = {
            let guard = self.staged.read();
            collect_overlay_entries_backward_from(
                &guard,
                key_prefix.map(Vec::as_slice),
                upper_bound_prefix.as_slice(),
            )
        };
        let parent_iter = self
            .store
            .merge_find_backward_from(key_prefix, upper_bound_prefix);
        if staged_entries.is_empty() {
            return parent_iter;
        }
        Box::new(MergeOverlayIter::new(
            parent_iter,
            staged_entries.into_iter(),
            SeekDirection::Backward,
        ))
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for RangeOverlaySnapshot {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.staged.get_mut().insert(key, Some(value));
        Ok(())
    }

    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.staged.get_mut().insert(key, None);
        Ok(())
    }
}

impl StoreSnapshot for RangeOverlaySnapshot {
    fn try_get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(entry) = self.staged.read().get(key) {
            return entry.clone();
        }
        self.store.get_bytes(key)
    }

    fn with_raw_value_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        {
            let guard = self.staged.read();
            if let Some(entry) = guard.get(key) {
                return match entry.as_deref() {
                    Some(bytes) => {
                        visitor(bytes);
                        true
                    }
                    None => false,
                };
            }
        }
        self.store.with_bytes(key, visitor)
    }

    fn store(&self) -> Arc<dyn Store> {
        Arc::new(self.store.clone())
    }

    fn try_commit(&mut self) -> SnapshotCommitResult {
        let staged = std::mem::take(self.staged.get_mut());
        if !staged.is_empty() {
            let mut overlay = self.store.overlay.write();
            overlay.extend(staged);
            self.store.generation.fetch_add(1, AtomicOrdering::AcqRel);
        }
        Ok(())
    }
}

/// Write-recording in-memory store that preserves tombstones (`None`) alongside
/// puts (`Some(value)`) so last-writer-wins deltas produced by an isolated range
/// worker can be merged into a durable store in strict ascending range order.
#[derive(Clone, Default)]
pub struct DeltaRecordingStore {
    deltas: Arc<RwLock<BTreeMap<Vec<u8>, Option<Vec<u8>>>>>,
}

impl std::fmt::Debug for DeltaRecordingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaRecordingStore")
            .field("entries", &self.deltas.try_read().map(|m| m.len()))
            .finish()
    }
}

impl DeltaRecordingStore {
    /// Creates an empty delta-recording store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drains all committed coalesced deltas (`Some(value)` = put, `None` = delete).
    #[must_use]
    pub fn take_deltas(&self) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        std::mem::take(&mut *self.deltas.write())
    }
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for DeltaRecordingStore {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.deltas.read().get(key.as_slice()).cloned().flatten()
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let guard = self.deltas.read();
        let entries: Vec<(Vec<u8>, Vec<u8>)> =
            collect_overlay_entries(&guard, key_prefix.map(Vec::as_slice), direction)
                .into_iter()
                .filter_map(|(k, v)| v.map(|val| (k, val)))
                .collect();
        Box::new(entries.into_iter())
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for DeltaRecordingStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        key.with_serialized_bytes(|raw| {
            self.deltas
                .read()
                .get(raw)
                .cloned()
                .flatten()
                .map(StorageItem::from_bytes)
        })
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix = key_prefix.map(StorageKey::to_array);
        let guard = self.deltas.read();
        let entries: Vec<(StorageKey, StorageItem)> =
            collect_overlay_entries(&guard, prefix.as_deref(), direction)
                .into_iter()
                .filter_map(|(k, v)| {
                    v.map(|val| (StorageKey::from_bytes(&k), StorageItem::from_bytes(val)))
                })
                .collect();
        Box::new(entries.into_iter())
    }
}

impl ReadOnlyStore for DeltaRecordingStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for DeltaRecordingStore {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.deltas.write().insert(key, Some(value));
        Ok(())
    }

    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.deltas.write().insert(key, None);
        Ok(())
    }
}

impl Store for DeltaRecordingStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        Arc::new(DeltaRecordingSnapshot {
            store: self.clone(),
            staged: RwLock::new(BTreeMap::new()),
        })
    }

    fn on_new_snapshot(&self, _handler: OnNewSnapshotDelegate) {}

    fn is_in_memory(&self) -> bool {
        true
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct DeltaRecordingSnapshot {
    store: DeltaRecordingStore,
    staged: RwLock<BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for DeltaRecordingSnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        if let Some(entry) = self.staged.read().get(key.as_slice()) {
            return entry.clone();
        }
        self.store.try_get(key)
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let staged_entries = {
            let guard = self.staged.read();
            collect_overlay_entries(&guard, key_prefix.map(Vec::as_slice), direction)
        };
        let parent_iter = self.store.find(key_prefix, direction);
        if staged_entries.is_empty() {
            return parent_iter;
        }
        Box::new(MergeOverlayIter::new(
            parent_iter,
            staged_entries.into_iter(),
            direction,
        ))
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for DeltaRecordingSnapshot {
    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.staged.get_mut().insert(key, Some(value));
        Ok(())
    }

    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.staged.get_mut().insert(key, None);
        Ok(())
    }
}

impl StoreSnapshot for DeltaRecordingSnapshot {
    fn store(&self) -> Arc<dyn Store> {
        Arc::new(self.store.clone())
    }

    fn try_commit(&mut self) -> SnapshotCommitResult {
        let staged = std::mem::take(self.staged.get_mut());
        if !staged.is_empty() {
            self.store.deltas.write().extend(staged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::providers::MemoryStore;
    use crate::persistence::store_snapshot::with_exclusive_snapshot;

    #[test]
    fn range_overlay_store_merges_puts_updates_and_tombstones_without_mutating_base() {
        let mut base_store = MemoryStore::new();
        base_store.put(b"a1".to_vec(), b"v1".to_vec()).unwrap();
        base_store.put(b"a2".to_vec(), b"v2".to_vec()).unwrap();
        base_store.put(b"a4".to_vec(), b"v4".to_vec()).unwrap();
        base_store.put(b"b1".to_vec(), b"vb".to_vec()).unwrap();

        let base_snap = base_store.snapshot();
        let overlay = RangeOverlayStore::new(base_snap);
        assert_eq!(
            ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::store_token(&overlay),
            0
        );

        let mut snap = overlay.snapshot();
        with_exclusive_snapshot(&mut snap, "overlay write", |s| {
            s.put(b"a2".to_vec(), b"v2_new".to_vec()).unwrap();
            s.put(b"a3".to_vec(), b"v3".to_vec()).unwrap();
            s.delete(b"a4".to_vec()).unwrap();
            s.try_commit().unwrap();
            Ok(())
        })
        .unwrap();

        assert_eq!(overlay.try_get(&b"a1".to_vec()), Some(b"v1".to_vec()));
        assert_eq!(overlay.try_get(&b"a2".to_vec()), Some(b"v2_new".to_vec()));
        assert_eq!(overlay.try_get(&b"a3".to_vec()), Some(b"v3".to_vec()));
        assert_eq!(overlay.try_get(&b"a4".to_vec()), None);

        let fwd: Vec<_> = overlay
            .find(Some(&b"a".to_vec()), SeekDirection::Forward)
            .collect();
        assert_eq!(
            fwd,
            vec![
                (b"a1".to_vec(), b"v1".to_vec()),
                (b"a2".to_vec(), b"v2_new".to_vec()),
                (b"a3".to_vec(), b"v3".to_vec()),
            ]
        );

        let bwd: Vec<_> = overlay
            .find(Some(&b"a".to_vec()), SeekDirection::Backward)
            .collect();
        assert_eq!(
            bwd,
            vec![
                (b"a3".to_vec(), b"v3".to_vec()),
                (b"a2".to_vec(), b"v2_new".to_vec()),
                (b"a1".to_vec(), b"v1".to_vec()),
            ]
        );

        let bwd_from: Vec<_> = overlay
            .find_backward_from(Some(&b"a".to_vec()), &b"a2".to_vec())
            .collect();
        assert_eq!(
            bwd_from,
            vec![
                (b"a2".to_vec(), b"v2_new".to_vec()),
                (b"a1".to_vec(), b"v1".to_vec()),
            ]
        );

        // Base store remains completely untouched.
        assert_eq!(base_store.try_get(&b"a2".to_vec()), Some(b"v2".to_vec()));
        assert_eq!(base_store.try_get(&b"a3".to_vec()), None);
        assert_eq!(base_store.try_get(&b"a4".to_vec()), Some(b"v4".to_vec()));
    }

    #[test]
    fn delta_recording_store_preserves_tombstones_and_last_writer_wins() {
        let store = DeltaRecordingStore::new();
        let mut snap = store.snapshot();
        with_exclusive_snapshot(&mut snap, "delta write", |s| {
            s.put(b"k1".to_vec(), b"v1".to_vec()).unwrap();
            s.put(b"k1".to_vec(), b"v2".to_vec()).unwrap();
            s.delete(b"k2".to_vec()).unwrap();
            s.put(b"k3".to_vec(), b"v3".to_vec()).unwrap();
            s.delete(b"k3".to_vec()).unwrap();
            s.try_commit().unwrap();
            Ok(())
        })
        .unwrap();

        let deltas = store.take_deltas();
        assert_eq!(deltas.get(b"k1".as_slice()), Some(&Some(b"v2".to_vec())));
        assert_eq!(deltas.get(b"k2".as_slice()), Some(&None));
        assert_eq!(deltas.get(b"k3".as_slice()), Some(&None));
        assert!(store.take_deltas().is_empty());
    }
}
