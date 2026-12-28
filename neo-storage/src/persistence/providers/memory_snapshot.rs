use super::memory_store::{
    MemoryStore, MemoryStoreState, PrefixUpperBuf, bounded_reverse_range,
    compute_slice_seek_bounds, is_empty_slice_range, prefix_bounds, with_opt_serialized_bytes,
};
use crate::error::{StorageError, StorageResult};
use crate::persistence::{
    read_only_store::ReadOnlyStoreGeneric,
    store::Store,
    store_snapshot::{RawScanRows, StoreSnapshot, finish_filtered_page},
    write_store::WriteStore,
};
use crate::types::{SeekDirection, StorageItem, StorageKey};
use parking_lot::RwLock;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

/// On-chain write operations on a snapshot cannot be concurrent.
type WriteBatch = RwLock<BTreeMap<Vec<u8>, Option<Vec<u8>>>>;

#[inline]
fn bound_contains_key(lower: &Bound<Vec<u8>>, upper: &Bound<Vec<u8>>, key: &[u8]) -> bool {
    let ok_low = match lower {
        Bound::Included(l) => key >= l.as_slice(),
        Bound::Excluded(l) => key > l.as_slice(),
        Bound::Unbounded => true,
    };
    if !ok_low {
        return false;
    }
    match upper {
        Bound::Included(u) => key <= u.as_slice(),
        Bound::Excluded(u) => key < u.as_slice(),
        Bound::Unbounded => true,
    }
}

#[inline]
fn is_empty_range_bounds(lower: &Bound<Vec<u8>>, upper: &Bound<Vec<u8>>) -> bool {
    match (lower, upper) {
        (Bound::Included(l) | Bound::Excluded(l), Bound::Excluded(u))
        | (Bound::Excluded(l), Bound::Included(u)) => u.as_slice() <= l.as_slice(),
        (Bound::Included(l), Bound::Included(u)) => u.as_slice() < l.as_slice(),
        _ => false,
    }
}

fn collect_sorted_range(
    state: &MemoryStoreState,
    snap_version: u64,
    batch: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    direction: SeekDirection,
    limit: usize,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    if limit == 0 || is_empty_range_bounds(&lower, &upper) {
        return Vec::new();
    }

    let precedes = |a: &[u8], b: &[u8]| match direction {
        SeekDirection::Forward => a.cmp(b),
        SeekDirection::Backward => b.cmp(a),
    };

    // Fast path: snapshot is at the head version (no undo entries needed)
    if snap_version >= state.version {
        if batch.is_empty() {
            let range = state.data.range((lower, upper));
            let cap = if limit == usize::MAX {
                0
            } else {
                limit.min(64)
            };
            let mut entries = Vec::with_capacity(cap);
            match direction {
                SeekDirection::Forward => {
                    for (k, v) in range.take(limit) {
                        entries.push((k.clone(), v.clone()));
                    }
                }
                SeekDirection::Backward => {
                    for (k, v) in range.rev().take(limit) {
                        entries.push((k.clone(), v.clone()));
                    }
                }
            }
            return entries;
        }

        let mut imm_iter: Box<dyn Iterator<Item = (&Vec<u8>, &Vec<u8>)>> = match direction {
            SeekDirection::Forward => Box::new(state.data.range((lower.clone(), upper.clone()))),
            SeekDirection::Backward => {
                Box::new(state.data.range((lower.clone(), upper.clone())).rev())
            }
        };
        let mut batch_iter: Box<dyn Iterator<Item = (&Vec<u8>, &Option<Vec<u8>>)>> = match direction
        {
            SeekDirection::Forward => Box::new(batch.range((lower, upper))),
            SeekDirection::Backward => Box::new(batch.range((lower, upper)).rev()),
        };

        let mut next_imm = imm_iter.next();
        let mut next_batch = batch_iter.next();
        let mut entries = Vec::with_capacity(limit.min(64));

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
        return entries;
    }

    // Historical MVCC path: collect earliest pre-mutation state per touched key in (lower, upper).
    let start = state.undo_start_index(snap_version);
    let mut hist_overlay: BTreeMap<&[u8], Option<&[u8]>> = BTreeMap::new();
    for (_, deltas) in state.undo_log.iter().skip(start) {
        for (k, prev) in deltas {
            if bound_contains_key(&lower, &upper, k.as_slice()) {
                hist_overlay.entry(k.as_slice()).or_insert(prev.as_deref());
            }
        }
    }

    let mut data_iter: Box<dyn Iterator<Item = (&Vec<u8>, &Vec<u8>)>> = match direction {
        SeekDirection::Forward => Box::new(state.data.range((lower.clone(), upper.clone()))),
        SeekDirection::Backward => Box::new(state.data.range((lower.clone(), upper.clone())).rev()),
    };
    let mut hist_iter: Box<dyn Iterator<Item = (&&[u8], &Option<&[u8]>)>> = match direction {
        SeekDirection::Forward => Box::new(hist_overlay.iter()),
        SeekDirection::Backward => Box::new(hist_overlay.iter().rev()),
    };
    let mut batch_iter: Box<dyn Iterator<Item = (&Vec<u8>, &Option<Vec<u8>>)>> = match direction {
        SeekDirection::Forward => Box::new(batch.range((lower, upper))),
        SeekDirection::Backward => Box::new(batch.range((lower, upper)).rev()),
    };

    let mut next_data = data_iter.next();
    let mut next_hist = hist_iter.next();
    let mut next_batch = batch_iter.next();
    let mut entries = Vec::with_capacity(limit.min(64));

    while entries.len() < limit {
        let mut min_key: Option<&[u8]> = None;
        if let Some((dk, _)) = next_data {
            min_key = Some(dk.as_slice());
        }
        if let Some((hk, _)) = next_hist {
            min_key = Some(match min_key {
                Some(mk) if precedes(hk, mk) == Ordering::Less => *hk,
                Some(mk) => mk,
                None => *hk,
            });
        }
        if let Some((bk, _)) = next_batch {
            min_key = Some(match min_key {
                Some(mk) if precedes(bk.as_slice(), mk) == Ordering::Less => bk.as_slice(),
                Some(mk) => mk,
                None => bk.as_slice(),
            });
        }
        let Some(k) = min_key else {
            break;
        };

        let batch_val = if let Some((bk, bv)) = next_batch
            && bk.as_slice() == k
        {
            next_batch = batch_iter.next();
            Some(bv.as_deref())
        } else {
            None
        };
        let hist_val = if let Some((hk, hv)) = next_hist
            && *hk == k
        {
            next_hist = hist_iter.next();
            Some(*hv)
        } else {
            None
        };
        let data_val = if let Some((dk, dv)) = next_data
            && dk.as_slice() == k
        {
            next_data = data_iter.next();
            Some(dv.as_slice())
        } else {
            None
        };

        let resolved = match batch_val {
            Some(bv) => bv,
            None => match hist_val {
                Some(hv) => hv,
                None => data_val,
            },
        };
        if let Some(val) = resolved {
            entries.push((k.to_vec(), val.to_vec()));
        }
    }

    entries
}

/// Point-in-time writable snapshot over a [`MemoryStore`].
pub struct MemorySnapshot {
    store: MemoryStore,
    state: Arc<RwLock<MemoryStoreState>>,
    head_pin_count: Arc<AtomicUsize>,
    metadata_id: usize,
    version: u64,
    pin_released: AtomicBool,
    has_writes: AtomicBool,
    write_batch: WriteBatch,
}

impl std::fmt::Debug for MemorySnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemorySnapshot")
            .field("version", &self.version)
            .field(
                "immutable_entries",
                &self.state.try_read().map(|s| s.data.len()),
            )
            .field(
                "pending_writes",
                &self.write_batch.try_read().map(|batch| batch.len()),
            )
            .finish_non_exhaustive()
    }
}

impl Drop for MemorySnapshot {
    fn drop(&mut self) {
        self.release_read_pin();
    }
}

impl MemorySnapshot {
    /// Creates a new MemorySnapshot pinned at `version`.
    pub(super) fn new(
        store: MemoryStore,
        state: Arc<RwLock<MemoryStoreState>>,
        head_pin_count: Arc<AtomicUsize>,
        metadata_id: usize,
        version: u64,
    ) -> Self {
        Self {
            store,
            state,
            head_pin_count,
            metadata_id,
            version,
            pin_released: AtomicBool::new(false),
            has_writes: AtomicBool::new(false),
            write_batch: RwLock::new(BTreeMap::new()),
        }
    }

    /// Gets the number of items in the write batch.
    pub fn write_batch_length(&self) -> usize {
        if !self.has_writes.load(AtomicOrdering::Acquire) {
            return 0;
        }
        self.write_batch.read().len()
    }
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for MemorySnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.try_get_bytes(key.as_slice())
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let (lower, upper) =
            key_prefix.map_or((Bound::Unbounded, Bound::Unbounded), |p| prefix_bounds(p));
        let state = self.state.read();
        let batch = self.write_batch.read();
        let entries = collect_sorted_range(
            &state,
            self.version,
            &batch,
            lower,
            upper,
            direction,
            usize::MAX,
        );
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
        let state = self.state.read();
        let batch = self.write_batch.read();
        let entries = collect_sorted_range(
            &state,
            self.version,
            &batch,
            lower,
            upper,
            SeekDirection::Backward,
            usize::MAX,
        );
        Box::new(entries.into_iter())
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for MemorySnapshot {
    fn delete(&mut self, key: Vec<u8>) -> crate::error::StorageResult<()> {
        self.write_batch.write().insert(key, None);
        self.has_writes.store(true, AtomicOrdering::Release);
        Ok(())
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> crate::error::StorageResult<()> {
        self.write_batch.write().insert(key, Some(value));
        self.has_writes.store(true, AtomicOrdering::Release);
        Ok(())
    }
}

impl StoreSnapshot for MemorySnapshot {
    fn pinned_rpc_view(&self) -> Option<(usize, u64)> {
        if self.metadata_id == 0
            || matches!(self.version, 0 | u64::MAX)
            || self.pin_released.load(AtomicOrdering::Acquire)
            || self.has_writes.load(AtomicOrdering::Acquire)
        {
            return None;
        }
        // Both values were captured under the same lock as the read pin.
        // The store identity changes on reset and the version on every write.
        Some((self.metadata_id, self.version))
    }

    fn memory_contract_metadata_id(&self) -> Option<usize> {
        self.pinned_rpc_view().map(|(id, _)| id)
    }

    fn try_get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        if self.has_writes.load(AtomicOrdering::Acquire)
            && let Some(batch_value) = self.write_batch.read().get(key)
        {
            return batch_value.clone();
        }
        let state = self.state.read();
        if self.version >= state.version {
            state.data.get(key).cloned()
        } else {
            state.get_at_version(self.version, key)
        }
    }

    fn with_raw_value_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        if self.has_writes.load(AtomicOrdering::Acquire) {
            let batch = self.write_batch.read();
            if let Some(batch_value) = batch.get(key) {
                return match batch_value.as_deref() {
                    Some(bytes) => {
                        visitor(bytes);
                        true
                    }
                    None => false,
                };
            }
        }
        let state = self.state.read();
        if self.version >= state.version {
            match state.data.get(key) {
                Some(bytes) => {
                    visitor(bytes.as_slice());
                    true
                }
                None => false,
            }
        } else {
            state.with_at_version(self.version, key, visitor)
        }
    }

    fn try_multi_get_bytes(&self, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if !self.has_writes.load(AtomicOrdering::Acquire) {
            let state = self.state.read();
            let latest = self.version >= state.version;
            let mut out = Vec::with_capacity(keys.len());
            if latest {
                for &key in keys {
                    out.push(state.data.get(key).cloned());
                }
            } else {
                for &key in keys {
                    out.push(state.get_at_version(self.version, key));
                }
            }
            return out;
        }
        let batch = self.write_batch.read();
        let state = self.state.read();
        let latest = self.version >= state.version;
        let mut out = Vec::with_capacity(keys.len());
        if batch.is_empty() {
            if latest {
                for &key in keys {
                    out.push(state.data.get(key).cloned());
                }
            } else {
                for &key in keys {
                    out.push(state.get_at_version(self.version, key));
                }
            }
        } else {
            for &key in keys {
                if let Some(batch_value) = batch.get(key) {
                    out.push(batch_value.clone());
                } else if latest {
                    out.push(state.data.get(key).cloned());
                } else {
                    out.push(state.get_at_version(self.version, key));
                }
            }
        }
        out
    }

    fn try_visit_logical_entries(
        &self,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> StorageResult<()>,
    ) -> StorageResult<()> {
        let state = self.state.read();
        if self.pin_released.load(AtomicOrdering::Acquire)
            || self.has_writes.load(AtomicOrdering::Acquire)
            || self.version == u64::MAX
        {
            return Err(StorageError::invalid_operation(
                "logical export requires a clean, pinned memory snapshot",
            ));
        }
        if self.version == state.version {
            for (key, value) in &state.data {
                visit(key, value)?;
            }
            return Ok(());
        }

        // A newer commit can leave this snapshot backed by the MVCC undo log.
        // Use the same merge as seek_limited_bytes without copying the whole view.
        let mut lower = Bound::Unbounded;
        let empty = BTreeMap::new();
        loop {
            let mut page = collect_sorted_range(
                &state,
                self.version,
                &empty,
                lower,
                Bound::Unbounded,
                SeekDirection::Forward,
                64,
            );
            for (key, value) in &page {
                visit(key, value)?;
            }
            let Some((last, _)) = page.pop() else {
                return Ok(());
            };
            lower = Bound::Excluded(last);
        }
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

        let has_writes = self.has_writes.load(AtomicOrdering::Acquire);
        let state = self.state.read();
        if self.version >= state.version && !has_writes {
            let prefix_upper = PrefixUpperBuf::for_opt_prefix(key_prefix);
            let (lower, upper) =
                compute_slice_seek_bounds(key_prefix, &prefix_upper, start, direction);
            if is_empty_slice_range(lower, upper) {
                return Vec::new();
            }
            let cap = if limit == usize::MAX {
                0
            } else {
                limit.min(64)
            };
            let mut entries = Vec::with_capacity(cap);
            let range = state.data.range::<[u8], _>((lower, upper));
            match direction {
                SeekDirection::Forward => {
                    for (k, v) in range.take(limit) {
                        entries.push((k.clone(), v.clone()));
                    }
                }
                SeekDirection::Backward => {
                    for (k, v) in range.rev().take(limit) {
                        entries.push((k.clone(), v.clone()));
                    }
                }
            }
            return entries;
        }

        let batch = self.write_batch.read();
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

        collect_sorted_range(&state, self.version, &batch, lower, upper, direction, limit)
    }

    fn seek_limited_storage_keys(
        &self,
        key_prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Option<Vec<(StorageKey, StorageItem)>> {
        if limit == 0 {
            return Some(Vec::new());
        }

        with_opt_serialized_bytes(key_prefix, |prefix_bytes| {
            with_opt_serialized_bytes(start, |start_bytes| {
                let has_writes = self.has_writes.load(AtomicOrdering::Acquire);
                let state = self.state.read();
                if self.version >= state.version && !has_writes {
                    let prefix_upper = PrefixUpperBuf::for_opt_prefix(prefix_bytes);
                    let (lower, upper) = compute_slice_seek_bounds(
                        prefix_bytes,
                        &prefix_upper,
                        start_bytes,
                        direction,
                    );
                    if is_empty_slice_range(lower, upper) {
                        return Some(Vec::new());
                    }
                    let cap = if limit == usize::MAX {
                        0
                    } else {
                        limit.min(64)
                    };
                    let mut entries = Vec::with_capacity(cap);
                    let range = state.data.range::<[u8], _>((lower, upper));
                    match direction {
                        SeekDirection::Forward => {
                            for (k, v) in range.take(limit) {
                                entries.push((
                                    StorageKey::from_bytes(k.as_slice()),
                                    StorageItem::from_bytes(v.clone()),
                                ));
                            }
                        }
                        SeekDirection::Backward => {
                            for (k, v) in range.rev().take(limit) {
                                entries.push((
                                    StorageKey::from_bytes(k.as_slice()),
                                    StorageItem::from_bytes(v.clone()),
                                ));
                            }
                        }
                    }
                    return Some(entries);
                }
                drop(state);
                Some(
                    self.seek_limited_bytes(prefix_bytes, start_bytes, direction, limit)
                        .into_iter()
                        .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
                        .collect(),
                )
            })
        })
    }

    fn seek_filtered_backward_bytes(
        &self,
        prefix: &[u8],
        before: &mut Vec<u8>,
        limit: usize,
        keep: &dyn Fn(&[u8]) -> bool,
    ) -> (RawScanRows, bool) {
        // A cursor within the prefix gives a borrowed, exact BTreeMap range.
        // Keep historical and dirty views on the regular overlay merge.
        if before.starts_with(prefix) && !self.has_writes.load(AtomicOrdering::Acquire) {
            let state = self.state.read();
            if self.version >= state.version {
                let bounds = (Bound::Included(prefix), Bound::Excluded(before.as_slice()));
                let mut rows = Vec::new();
                let mut last = None;
                for (i, (k, v)) in state
                    .data
                    .range::<[u8], _>(bounds)
                    .rev()
                    .take(limit)
                    .enumerate()
                {
                    if keep(k) {
                        if rows.is_empty() {
                            rows.reserve_exact(limit.min(64));
                        }
                        rows.push((k.clone(), v.clone()));
                    }
                    if i + 1 == limit {
                        last = Some(k);
                    }
                }
                if let Some(k) = last {
                    before.clone_from(k);
                }
                return (rows, last.is_some());
            }
        }
        let rows =
            self.seek_limited_bytes(Some(prefix), Some(before), SeekDirection::Backward, limit);
        finish_filtered_page(rows, before, limit, keep)
    }

    fn store(&self) -> Arc<dyn Store> {
        Arc::new(self.store.clone())
    }

    fn state_generation(&self) -> u64 {
        self.store.state_generation()
    }

    fn release_read_pin(&self) {
        if !self.pin_released.swap(true, AtomicOrdering::AcqRel) {
            let state = self.state.read();
            if self.version == state.version {
                self.head_pin_count.fetch_sub(1, AtomicOrdering::AcqRel);
                return;
            }
            drop(state);
            self.state.write().release_snapshot(self.version);
        }
    }

    fn try_commit(&mut self) -> crate::persistence::store_snapshot::SnapshotCommitResult {
        if self.has_writes.swap(false, AtomicOrdering::AcqRel) {
            let mut batch = self.write_batch.write();
            self.store.apply_batch(&batch);
            batch.clear();
        } else {
            self.store.apply_batch(&BTreeMap::new());
        }
        Ok(())
    }
}
