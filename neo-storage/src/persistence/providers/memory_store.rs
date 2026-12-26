use super::memory_snapshot::MemorySnapshot;
use crate::impl_default_via_new;
use crate::persistence::{
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    store::{OnNewSnapshotDelegate, SnapshotHandlers, Store},
    store_snapshot::StoreSnapshot,
    write_store::WriteStore,
};
use crate::types::{SeekDirection, StorageItem, storage_key::StorageKey};
use parking_lot::RwLock;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// MVCC state for [`MemoryStore`]: head map plus a bounded undo log that retains
/// pre-mutation values only while older [`MemorySnapshot`]s remain alive.
pub(super) struct MemoryStoreState {
    // Shared by all clones. An address could be reused after the store drops.
    metadata_id: usize,
    pub(super) data: BTreeMap<Vec<u8>, Vec<u8>>,
    pub(super) version: u64,
    /// Sorted `(version, live snapshot count)` pairs; versions are registered in
    /// non-decreasing order, so the common single-version case is the tail entry.
    pub(super) snapshot_counts: Vec<(u64, usize)>,
    pub(super) undo_log: VecDeque<(u64, Vec<(Vec<u8>, Option<Vec<u8>>)>)>,
}

impl MemoryStoreState {
    fn next_metadata_id() -> usize {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
        NEXT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .unwrap_or(0)
    }

    fn new() -> Self {
        Self {
            metadata_id: Self::next_metadata_id(),
            data: BTreeMap::new(),
            version: 0,
            snapshot_counts: Vec::new(),
            undo_log: VecDeque::new(),
        }
    }

    pub(super) fn register_snapshot_count(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let ver = self.version;
        if let Some(last) = self.snapshot_counts.last_mut() {
            if last.0 == ver {
                last.1 += count;
                return;
            }
            if last.0 < ver {
                self.snapshot_counts.push((ver, count));
                return;
            }
        }
        match self
            .snapshot_counts
            .binary_search_by_key(&ver, |&(version, _)| version)
        {
            Ok(index) => self.snapshot_counts[index].1 += count,
            Err(index) => self.snapshot_counts.insert(index, (ver, count)),
        }
    }

    /// Absorbs snapshots pinned lock-free at `self.version` into `snapshot_counts`
    /// while holding the exclusive write lock right before mutating `self.data`.
    #[inline]
    pub(super) fn absorb_head_pins(&mut self, head_pin_count: &AtomicUsize) {
        let head_pins = head_pin_count.swap(0, Ordering::AcqRel);
        if head_pins > 0 {
            self.register_snapshot_count(head_pins);
        }
    }

    pub(super) fn release_snapshot(&mut self, version: u64) {
        if let Ok(index) = self
            .snapshot_counts
            .binary_search_by_key(&version, |&(entry, _)| entry)
        {
            if self.snapshot_counts[index].1 <= 1 {
                self.snapshot_counts.remove(index);
            } else {
                self.snapshot_counts[index].1 -= 1;
            }
        }
        self.prune_undo_log();
    }

    fn prune_undo_log(&mut self) {
        if let Some(&(min_ver, _)) = self.snapshot_counts.first() {
            while self.undo_log.front().is_some_and(|(v, _)| *v < min_ver) {
                self.undo_log.pop_front();
            }
        } else {
            self.undo_log.clear();
        }
    }

    #[inline]
    pub(super) fn has_live_snapshots(&self) -> bool {
        !self.snapshot_counts.is_empty()
    }

    /// Resolves `key` at historical snapshot version `snap_ver` (`snap_ver < self.version`).
    pub(super) fn get_at_version(&self, snap_ver: u64, key: &[u8]) -> Option<Vec<u8>> {
        let mut out = None;
        self.with_at_version(snap_ver, key, &mut |bytes| {
            out = Some(bytes.to_vec());
        });
        out
    }

    /// Borrows `key` at historical snapshot version `snap_ver` without allocating.
    pub(super) fn with_at_version(
        &self,
        snap_ver: u64,
        key: &[u8],
        visitor: &mut dyn FnMut(&[u8]),
    ) -> bool {
        if snap_ver < self.version {
            let start = self.undo_start_index(snap_ver);
            for (_, deltas) in self.undo_log.iter().skip(start) {
                for (k, prev) in deltas {
                    if k.as_slice() == key {
                        return match prev.as_deref() {
                            Some(bytes) => {
                                visitor(bytes);
                                true
                            }
                            None => false,
                        };
                    }
                }
            }
        }
        match self.data.get(key) {
            Some(bytes) => {
                visitor(bytes.as_slice());
                true
            }
            None => false,
        }
    }

    /// Returns the first `undo_log` index with `entry_version >= snap_ver`.
    pub(super) fn undo_start_index(&self, snap_ver: u64) -> usize {
        let mut lo = 0usize;
        let mut hi = self.undo_log.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.undo_log[mid].0 < snap_ver {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn commit_undo(&mut self, undo_entries: Vec<(Vec<u8>, Option<Vec<u8>>)>) {
        if !undo_entries.is_empty() {
            let ver = self.version;
            self.undo_log.push_back((ver, undo_entries));
        }
        self.version = self.version.saturating_add(1);
    }
}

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

/// Stack-backed exclusive upper bound for a byte prefix (`<= 128` bytes inline,
/// heap fallback for longer prefixes), avoiding `Vec<u8>` allocations on BTreeMap seeks.
pub(crate) enum PrefixUpperBuf {
    Unbounded,
    Inline { buf: [u8; 128], len: usize },
    Heap(Vec<u8>),
}

impl PrefixUpperBuf {
    #[inline]
    pub(crate) fn for_opt_prefix(prefix: Option<&[u8]>) -> Self {
        let Some(prefix) = prefix else {
            return Self::Unbounded;
        };
        let Some(index) = prefix.iter().rposition(|byte| *byte != u8::MAX) else {
            return Self::Unbounded;
        };
        let len = index + 1;
        if len <= 128 {
            let mut buf = [0u8; 128];
            buf[..len].copy_from_slice(&prefix[..len]);
            buf[index] = buf[index].wrapping_add(1);
            Self::Inline { buf, len }
        } else {
            let mut upper = prefix[..len].to_vec();
            upper[index] = upper[index].wrapping_add(1);
            Self::Heap(upper)
        }
    }

    #[inline]
    pub(crate) fn as_bound(&self) -> Bound<&[u8]> {
        match self {
            Self::Unbounded => Bound::Unbounded,
            Self::Inline { buf, len } => Bound::Excluded(&buf[..*len]),
            Self::Heap(v) => Bound::Excluded(v.as_slice()),
        }
    }
}

#[inline]
pub(crate) fn is_empty_slice_range(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> bool {
    match (lower, upper) {
        (Bound::Included(l) | Bound::Excluded(l), Bound::Excluded(u))
        | (Bound::Excluded(l), Bound::Included(u)) => u <= l,
        (Bound::Included(l), Bound::Included(u)) => u < l,
        _ => false,
    }
}

#[inline]
pub(crate) fn compute_slice_seek_bounds<'a>(
    prefix: Option<&'a [u8]>,
    prefix_upper: &'a PrefixUpperBuf,
    start: Option<&'a [u8]>,
    direction: SeekDirection,
) -> (Bound<&'a [u8]>, Bound<&'a [u8]>) {
    let prefix_lower = prefix.map_or(Bound::Unbounded, Bound::Included);
    let prefix_upper_bound = prefix_upper.as_bound();
    match direction {
        SeekDirection::Forward => {
            let lower = match (prefix_lower, start) {
                (Bound::Included(p), Some(cursor)) if cursor < p => Bound::Included(p),
                (_, Some(cursor)) => Bound::Excluded(cursor),
                (bound, None) => bound,
            };
            (lower, prefix_upper_bound)
        }
        SeekDirection::Backward => {
            let upper = match (prefix_upper_bound, start) {
                (Bound::Excluded(u), Some(cursor)) if u <= cursor => Bound::Excluded(u),
                (_, Some(cursor)) => Bound::Excluded(cursor),
                (bound, None) => bound,
            };
            (prefix_lower, upper)
        }
    }
}

#[inline]
pub(crate) fn with_opt_serialized_bytes<R>(
    key: Option<&StorageKey>,
    f: impl FnOnce(Option<&[u8]>) -> R,
) -> R {
    match key {
        Some(k) => k.with_serialized_bytes(|bytes| f(Some(bytes))),
        None => f(None),
    }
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
    if let (Bound::Included(lower_key), Bound::Excluded(upper_key)) = (&lower, &upper)
        && upper_key.as_slice() <= lower_key.as_slice()
    {
        return None;
    }
    Some((lower, upper))
}

/// An in-memory Store implementation that uses BTreeMap with MVCC undo-log snapshots.
pub struct MemoryStore {
    inner: Arc<RwLock<MemoryStoreState>>,
    snapshot_handlers: SnapshotHandlers,
    /// Monotonic commit version shared by every clone and snapshot of this store.
    generation: Arc<AtomicU64>,
    /// Live unreleased snapshots pinned to the current head `state.version`.
    ///
    /// Incremented under `inner.read()` in `snapshot()`, decremented under
    /// `inner.read()` in `release_read_pin()` when `snap.version == state.version`,
    /// and drained into `state.snapshot_counts` under `inner.write()` before any
    /// mutation advances `state.version`. This keeps snapshot creation and drop
    /// 100% write-lock-free in the common case while remaining strictly linearizable.
    head_pin_count: Arc<AtomicUsize>,
}

impl std::fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryStore")
            .field("entries", &self.inner.try_read().map(|s| s.data.len()))
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl MemoryStore {
    /// Creates a new MemoryStore.
    pub fn new() -> Self {
        let state = MemoryStoreState::new();
        Self {
            inner: Arc::new(RwLock::new(state)),
            snapshot_handlers: SnapshotHandlers::default(),
            generation: Arc::new(AtomicU64::new(0)),
            head_pin_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Resets the store, clearing all data while preserving live snapshot isolation.
    pub fn reset(&self) {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        // A reset can reuse deployment IDs and counters. Pinned snapshots
        // keep the old identity until they are released.
        state.metadata_id = MemoryStoreState::next_metadata_id();
        if state.has_live_snapshots() {
            let undo: Vec<_> = std::mem::take(&mut state.data)
                .into_iter()
                .map(|(k, v)| (k, Some(v)))
                .collect();
            state.commit_undo(undo);
        } else {
            state.data.clear();
            state.version = state.version.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

impl_default_via_new!(MemoryStore);

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for MemoryStore {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.inner.read().data.get(key.as_slice()).cloned()
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let state = self.inner.read();
        let data = &state.data;

        // Use the BTreeMap range for the prefix instead of scanning the whole
        // store. This keeps prefix scans proportional to the matching range.
        let mut entries: Vec<_> = match key_prefix {
            Some(prefix) => {
                let (start, end) = prefix_bounds(prefix);
                data.range((start, end))
                    .map(|(k, v)| (k.as_slice().to_vec(), v.clone()))
                    .collect()
            }
            None => data
                .iter()
                .map(|(k, v)| (k.as_slice().to_vec(), v.clone()))
                .collect(),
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
        let state = self.inner.read();
        let entries: Vec<_> = state
            .data
            .range((lower, upper))
            .rev()
            .map(|(k, v)| (k.as_slice().to_vec(), v.clone()))
            .collect();
        Box::new(entries.into_iter())
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for MemoryStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        key.with_serialized_bytes(|raw_key| {
            self.inner
                .read()
                .data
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
        let state = self.inner.read();
        let prefix_bytes = key_prefix.map(crate::types::storage_key::StorageKey::to_array);

        let entries: Vec<_> = match prefix_bytes.as_deref() {
            Some(prefix) => {
                let (start, end) = prefix_bounds(prefix);
                let range = state.data.range((start, end));
                match direction {
                    SeekDirection::Forward => range
                        .map(|(key, value)| {
                            (
                                StorageKey::from_bytes(key.as_slice()),
                                StorageItem::from_bytes(value.clone()),
                            )
                        })
                        .collect(),
                    SeekDirection::Backward => range
                        .rev()
                        .map(|(key, value)| {
                            (
                                StorageKey::from_bytes(key.as_slice()),
                                StorageItem::from_bytes(value.clone()),
                            )
                        })
                        .collect(),
                }
            }
            None => match direction {
                SeekDirection::Forward => state
                    .data
                    .iter()
                    .map(|(key, value)| {
                        (
                            StorageKey::from_bytes(key.as_slice()),
                            StorageItem::from_bytes(value.clone()),
                        )
                    })
                    .collect(),
                SeekDirection::Backward => state
                    .data
                    .iter()
                    .rev()
                    .map(|(key, value)| {
                        (
                            StorageKey::from_bytes(key.as_slice()),
                            StorageItem::from_bytes(value.clone()),
                        )
                    })
                    .collect(),
            },
        };

        Box::new(entries.into_iter())
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for MemoryStore {
    fn delete(&mut self, key: Vec<u8>) -> crate::error::StorageResult<()> {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        let prev = state.data.remove(key.as_slice());
        if state.has_live_snapshots() && prev.is_some() {
            state.commit_undo(vec![(key, prev)]);
        } else {
            state.version = state.version.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> crate::error::StorageResult<()> {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        let track = state.has_live_snapshots();
        if track {
            let prev = state.data.insert(key.clone(), value);
            state.commit_undo(vec![(key, prev)]);
        } else {
            state.data.insert(key, value);
            state.version = state.version.saturating_add(1);
        }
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

        with_opt_serialized_bytes(key_prefix, |prefix_bytes| {
            with_opt_serialized_bytes(start, |start_bytes| {
                let prefix_upper = PrefixUpperBuf::for_opt_prefix(prefix_bytes);
                let (lower, upper) =
                    compute_slice_seek_bounds(prefix_bytes, &prefix_upper, start_bytes, direction);
                if is_empty_slice_range(lower, upper) {
                    return Vec::new();
                }

                let state = self.inner.read();
                let range = state.data.range::<[u8], _>((lower, upper));
                let mut entries = Vec::with_capacity(limit.min(64));
                match direction {
                    SeekDirection::Forward => {
                        for (key, value) in range.take(limit) {
                            entries.push((
                                StorageKey::from_bytes(key.as_slice()),
                                StorageItem::from_bytes(value.clone()),
                            ));
                        }
                    }
                    SeekDirection::Backward => {
                        for (key, value) in range.rev().take(limit) {
                            entries.push((
                                StorageKey::from_bytes(key.as_slice()),
                                StorageItem::from_bytes(value.clone()),
                            ));
                        }
                    }
                }
                entries
            })
        })
    }
}

impl Store for MemoryStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        let (metadata_id, version) = {
            let state = self.inner.read();
            self.head_pin_count.fetch_add(1, Ordering::AcqRel);
            (state.metadata_id, state.version)
        };
        let snapshot = Arc::new(MemorySnapshot::new(
            self.clone(),
            Arc::clone(&self.inner),
            Arc::clone(&self.head_pin_count),
            metadata_id,
            version,
        ));

        // Trigger event
        self.snapshot_handlers.trigger(self, snapshot.clone());

        snapshot
    }

    fn with_raw_value_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        let state = self.inner.read();
        match state.data.get(key) {
            Some(bytes) => {
                visitor(bytes.as_slice());
                true
            }
            None => false,
        }
    }

    fn with_consistent_raw_reader(
        &self,
        f: &mut dyn FnMut(&dyn crate::persistence::ConsistentRawReader),
    ) -> bool {
        struct MemoryConsistentReader<'a> {
            data: &'a BTreeMap<Vec<u8>, Vec<u8>>,
            view: Option<(usize, u64)>,
        }
        impl crate::persistence::ConsistentRawReader for MemoryConsistentReader<'_> {
            #[inline]
            fn with_raw_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
                match self.data.get(key) {
                    Some(bytes) => {
                        visitor(bytes.as_slice());
                        true
                    }
                    None => false,
                }
            }

            #[inline]
            fn view_id(&self) -> Option<(usize, u64)> {
                self.view
            }
        }
        let state = self.inner.read();
        let view = (state.metadata_id != 0 && !matches!(state.version, 0 | u64::MAX))
            .then_some((state.metadata_id, state.version));
        let reader = MemoryConsistentReader {
            data: &state.data,
            view,
        };
        f(&reader);
        true
    }

    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
        self.snapshot_handlers.register(handler);
    }

    fn state_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn is_in_memory(&self) -> bool {
        true
    }

    fn supports_direct_commit(&self) -> bool {
        true
    }

    fn supports_owned_raw_commit(&self) -> bool {
        true
    }

    fn commit_tracked_and_raw_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &[(Vec<u8>, Vec<u8>)],
        _profiler: Option<&dyn crate::persistence::StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        let track = state.has_live_snapshots();
        let mut undo = if track {
            Vec::with_capacity(entries.len() + raw_puts.len())
        } else {
            Vec::new()
        };
        let data = &mut state.data;
        for (key, value) in entries.iter() {
            key.with_serialized_bytes(|raw_key| match value {
                Some(bytes) => {
                    if let Some(existing) = data.get_mut(raw_key) {
                        if track {
                            undo.push((raw_key.to_vec(), Some(existing.clone())));
                        }
                        existing.clear();
                        existing.extend_from_slice(bytes);
                    } else {
                        if track {
                            undo.push((raw_key.to_vec(), None));
                        }
                        data.insert(raw_key.to_vec(), bytes.to_vec());
                    }
                }
                None => {
                    let prev = data.remove(raw_key);
                    if track && prev.is_some() {
                        undo.push((raw_key.to_vec(), prev));
                    }
                }
            });
        }
        for (key, value) in raw_puts {
            if let Some(existing) = data.get_mut(key.as_slice()) {
                if track {
                    undo.push((key.clone(), Some(existing.clone())));
                }
                existing.clear();
                existing.extend_from_slice(value);
            } else {
                if track {
                    undo.push((key.clone(), None));
                }
                data.insert(key.clone(), value.clone());
            }
        }
        if track {
            state.commit_undo(undo);
        } else {
            state.version = state.version.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        Some(Ok(()))
    }

    fn commit_tracked_and_owned_raw_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        mut raw_puts: Vec<(Vec<u8>, Vec<u8>)>,
        _profiler: Option<&dyn crate::persistence::StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        let track = state.has_live_snapshots();
        let mut undo = if track {
            Vec::with_capacity(entries.len() + raw_puts.len())
        } else {
            Vec::new()
        };
        if entries.len() > 1 {
            entries.sort_unstable_by(|left, right| left.0.compare_serialized(right.0));
        }
        // Independent raw node writes arrive in traversal/hash order; applying them
        // in backing-key order keeps BTreeMap leaf descent local. Stable so duplicate
        // keys still resolve last-write-wins.
        if raw_puts.len() > 1 {
            raw_puts.sort_by(|left, right| left.0.cmp(&right.0));
        }
        let data = &mut state.data;
        for (key, value) in entries.iter() {
            key.with_serialized_bytes(|raw_key| match value {
                Some(bytes) => {
                    if let Some(existing) = data.get_mut(raw_key) {
                        if track {
                            undo.push((raw_key.to_vec(), Some(existing.clone())));
                        }
                        existing.clear();
                        existing.extend_from_slice(bytes);
                    } else {
                        if track {
                            undo.push((raw_key.to_vec(), None));
                        }
                        data.insert(raw_key.to_vec(), bytes.to_vec());
                    }
                }
                None => {
                    let prev = data.remove(raw_key);
                    if track && prev.is_some() {
                        undo.push((raw_key.to_vec(), prev));
                    }
                }
            });
        }
        for (key, value) in raw_puts {
            match data.entry(key) {
                Entry::Occupied(mut occupied) => {
                    let previous = occupied.insert(value);
                    if track {
                        undo.push((occupied.key().clone(), Some(previous)));
                    }
                }
                Entry::Vacant(vacant) => {
                    if track {
                        undo.push((vacant.key().clone(), None));
                    }
                    vacant.insert(value);
                }
            }
        }
        if track {
            state.commit_undo(undo);
        } else {
            state.version = state.version.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        Some(Ok(()))
    }

    fn supports_raw_arena_commit(&self) -> bool {
        true
    }

    fn commit_raw_arena_and_deletes(
        &self,
        puts: &crate::persistence::data_cache::RawWriteArena,
        deletes: &[Vec<u8>],
        _profiler: Option<&dyn crate::persistence::StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        let track = state.has_live_snapshots();
        let data = &mut state.data;
        if track {
            let mut undo = Vec::with_capacity(puts.len() + deletes.len());
            for key in deletes {
                if let Some(prev) = data.remove(key.as_slice()) {
                    undo.push((key.clone(), Some(prev)));
                }
            }
            for (key, val) in puts.iter() {
                if let Some(existing) = data.get_mut(key) {
                    undo.push((key.to_vec(), Some(existing.clone())));
                    existing.clear();
                    existing.extend_from_slice(val);
                } else {
                    undo.push((key.to_vec(), None));
                    data.insert(key.to_vec(), val.to_vec());
                }
            }
            state.commit_undo(undo);
        } else {
            for key in deletes {
                data.remove(key.as_slice());
            }
            for (key, val) in puts.iter() {
                if let Some(existing) = data.get_mut(key) {
                    existing.clear();
                    existing.extend_from_slice(val);
                } else {
                    data.insert(key.to_vec(), val.to_vec());
                }
            }
            state.version = state.version.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        Some(Ok(()))
    }

    fn supports_owned_entry_commit(&self) -> bool {
        true
    }

    fn commit_owned_entry_changes(
        &self,
        mut entries: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        mut raw_puts: Vec<(Vec<u8>, Vec<u8>)>,
        _profiler: Option<&dyn crate::persistence::StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        let track = state.has_live_snapshots();
        let data = &mut state.data;
        if track {
            if entries.len() > 1 {
                entries.sort_by(|left, right| left.0.cmp(&right.0));
            }
            if raw_puts.len() > 1 {
                raw_puts.sort_by(|left, right| left.0.cmp(&right.0));
            }
            let mut undo = Vec::with_capacity(entries.len() + raw_puts.len());
            for (key, value) in entries {
                match value {
                    Some(value) => match data.entry(key) {
                        Entry::Occupied(mut occupied) => {
                            let previous = occupied.insert(value);
                            undo.push((occupied.key().clone(), Some(previous)));
                        }
                        Entry::Vacant(vacant) => {
                            undo.push((vacant.key().clone(), None));
                            vacant.insert(value);
                        }
                    },
                    None => {
                        if let Some(previous) = data.remove(key.as_slice()) {
                            undo.push((key, Some(previous)));
                        }
                    }
                }
            }
            for (key, value) in raw_puts {
                match data.entry(key) {
                    Entry::Occupied(mut occupied) => {
                        let previous = occupied.insert(value);
                        undo.push((occupied.key().as_slice().to_vec(), Some(previous)));
                    }
                    Entry::Vacant(vacant) => {
                        undo.push((vacant.key().as_slice().to_vec(), None));
                        vacant.insert(value);
                    }
                }
            }
            state.commit_undo(undo);
        } else {
            for (key, value) in entries {
                match value {
                    Some(value) => {
                        data.insert(key, value);
                    }
                    None => {
                        data.remove(key.as_slice());
                    }
                }
            }
            for (key, value) in raw_puts {
                data.insert(key, value);
            }
            state.version = state.version.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        Some(Ok(()))
    }

    fn commit_tracked_and_raw_arena(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &crate::persistence::data_cache::RawWriteArena,
        owned_puts: &[(Vec<u8>, Vec<u8>)],
        singletons: &[(Vec<u8>, Vec<u8>)],
        _profiler: Option<&dyn crate::persistence::StoreCommitProfiler>,
    ) -> Option<crate::error::StorageResult<()>> {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        let track = state.has_live_snapshots();
        let mut undo = if track {
            Vec::with_capacity(entries.len() + raw_puts.len() + owned_puts.len() + singletons.len())
        } else {
            Vec::new()
        };
        let data = &mut state.data;
        for (key, value) in entries.iter() {
            key.with_serialized_bytes(|raw_key| match value {
                Some(bytes) => {
                    if let Some(existing) = data.get_mut(raw_key) {
                        if track {
                            undo.push((raw_key.to_vec(), Some(existing.clone())));
                        }
                        existing.clear();
                        existing.extend_from_slice(bytes);
                    } else {
                        if track {
                            undo.push((raw_key.to_vec(), None));
                        }
                        data.insert(raw_key.to_vec(), bytes.to_vec());
                    }
                }
                None => {
                    let prev = data.remove(raw_key);
                    if track && prev.is_some() {
                        undo.push((raw_key.to_vec(), prev));
                    }
                }
            });
        }
        let mut apply_slice = |key: &[u8], val: &[u8]| {
            if let Some(existing) = data.get_mut(key) {
                if track {
                    undo.push((key.to_vec(), Some(existing.clone())));
                }
                existing.clear();
                existing.extend_from_slice(val);
            } else {
                if track {
                    undo.push((key.to_vec(), None));
                }
                data.insert(key.to_vec(), val.to_vec());
            }
        };
        for (key, val) in raw_puts.iter() {
            apply_slice(key, val);
        }
        for (key, val) in owned_puts {
            apply_slice(key.as_slice(), val.as_slice());
        }
        for (key, val) in singletons {
            apply_slice(key.as_slice(), val.as_slice());
        }
        if track {
            state.commit_undo(undo);
        } else {
            state.version = state.version.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        Some(Ok(()))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Clone for MemoryStore {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            snapshot_handlers: SnapshotHandlers::default(),
            generation: Arc::clone(&self.generation),
            head_pin_count: Arc::clone(&self.head_pin_count),
        }
    }
}

impl MemoryStore {
    /// Applies a batch of write operations to the underlying store.
    pub fn apply_batch(&self, batch: &std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>) {
        let mut state = self.inner.write();
        state.absorb_head_pins(&self.head_pin_count);
        let track = state.has_live_snapshots();
        let mut undo = if track {
            Vec::with_capacity(batch.len())
        } else {
            Vec::new()
        };
        let data = &mut state.data;
        for (key, value) in batch {
            match value {
                Some(v) => {
                    let prev = data.insert(key.clone(), v.clone());
                    if track {
                        undo.push((key.clone(), prev));
                    }
                }
                None => {
                    let prev = data.remove(key.as_slice());
                    if track && prev.is_some() {
                        undo.push((key.clone(), prev));
                    }
                }
            }
        }
        if track {
            state.commit_undo(undo);
        } else {
            state.version = state.version.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::{ReadOnlyStoreGeneric, Store, StoreSnapshot};

    #[test]
    fn rpc_view_identifies_only_the_same_pinned_contents() {
        let mut store = MemoryStore::new();
        assert_eq!(store.snapshot().pinned_rpc_view(), None);
        store.put(vec![1], vec![2]).unwrap();
        let old = store.snapshot();
        let view = old.pinned_rpc_view().unwrap();
        assert_eq!(store.clone().snapshot().pinned_rpc_view(), Some(view));
        assert_eq!(old.mvcc_epoch(), None);

        store.put(vec![1], vec![3]).unwrap();
        let changed = store.snapshot().pinned_rpc_view().unwrap();
        assert_eq!(view.0, changed.0);
        assert_ne!(view.1, changed.1);
        store.reset();
        store.put(vec![1], vec![2]).unwrap();
        let mut fresh = store.snapshot();
        assert_ne!(fresh.pinned_rpc_view().unwrap().0, view.0);
        assert_eq!(old.pinned_rpc_view(), Some(view));
        assert_eq!(old.try_get_bytes(&[1]), Some(vec![2]));
        Arc::get_mut(&mut fresh).unwrap().delete(vec![1]).unwrap();
        assert_eq!(fresh.pinned_rpc_view(), None);
        old.release_read_pin();
        assert_eq!(old.pinned_rpc_view(), None);

        let exhausted = MemoryStore::new();
        exhausted.inner.write().version = u64::MAX;
        assert_eq!(exhausted.snapshot().pinned_rpc_view(), None);
    }

    #[test]
    fn memory_contract_metadata_distinguishes_stores_resets_and_pins() {
        let mut a = MemoryStore::new();
        let mut b = MemoryStore::new();
        assert!(a.snapshot().memory_contract_metadata_id().is_none());
        a.put(vec![1], vec![2]).unwrap();
        b.put(vec![1], vec![3]).unwrap();
        let old = a.snapshot();
        let scope = old.memory_contract_metadata_id().unwrap();
        assert_eq!(old.store_token(), 0);
        assert_eq!(old.mvcc_epoch(), None);
        assert_eq!(
            a.clone().snapshot().memory_contract_metadata_id(),
            Some(scope)
        );
        let second = b.snapshot().memory_contract_metadata_id().unwrap();
        assert_ne!(second, scope);
        b.reset();
        b.put(vec![1], vec![5]).unwrap();
        assert_ne!(b.snapshot().memory_contract_metadata_id().unwrap(), second);
        for i in 0..32 {
            a.put(vec![0], vec![i]).unwrap();
            assert_eq!(a.snapshot().memory_contract_metadata_id(), Some(scope));
        }

        a.reset();
        a.put(vec![1], vec![4]).unwrap();
        let mut batch = a.snapshot();
        assert_ne!(batch.memory_contract_metadata_id().unwrap(), scope);
        assert_eq!(old.memory_contract_metadata_id(), Some(scope));
        assert_eq!(old.try_get_bytes(&[1]), Some(vec![2]));
        Arc::get_mut(&mut batch).unwrap().delete(vec![1]).unwrap();
        assert!(batch.memory_contract_metadata_id().is_none());
        old.release_read_pin();
        assert!(old.memory_contract_metadata_id().is_none());

        let exhausted = MemoryStore::new();
        exhausted.inner.write().version = u64::MAX;
        assert!(exhausted.snapshot().memory_contract_metadata_id().is_none());
    }

    #[test]
    fn contract_metadata_scope_excludes_direct_and_staged_views() {
        use crate::persistence::StoreCache;
        let mut store = MemoryStore::new();
        store.put(vec![1], vec![2]).unwrap();
        let direct = StoreCache::new(Arc::new(store.clone()));
        assert!(direct.data_cache().memory_contract_metadata_id().is_none());
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        let parent = cache.data_cache();
        let scope = parent.memory_contract_metadata_id().unwrap();
        let child = parent.clone_cache();
        assert!(child.contract_metadata_epoch().is_none());
        child.add(
            StorageKey::new(-4, vec![1]),
            StorageItem::from_bytes(vec![0]),
        );
        assert_eq!(child.memory_contract_metadata_id(), Some(scope));
        let fork = child.fork_isolated();
        fork.add(
            StorageKey::new(-1, vec![2]),
            StorageItem::from_bytes(vec![3]),
        );
        assert!(fork.memory_contract_metadata_id().is_none());
        assert_eq!(parent.memory_contract_metadata_id(), Some(scope));
        parent.add(
            StorageKey::new(-1, vec![4]),
            StorageItem::from_bytes(vec![5]),
        );
        assert!(child.memory_contract_metadata_id().is_none());
    }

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

    #[test]
    fn mvcc_snapshots_isolate_multi_version_mutations_and_prune_undo_log() {
        let mut store = MemoryStore::new();
        store.put(vec![1, 1], vec![10]).unwrap();
        store.put(vec![1, 2], vec![20]).unwrap();
        store.put(vec![1, 3], vec![30]).unwrap();

        let snap0 = store.snapshot();

        // Mutation v0 -> v1: overwrite [1,2], delete [1,3], insert [1,4]
        store.put(vec![1, 2], vec![21]).unwrap();
        store.delete(vec![1, 3]).unwrap();
        store.put(vec![1, 4], vec![40]).unwrap();
        let snap1 = store.snapshot();

        // Mutation v1 -> v2 via reset and re-seed
        store.reset();
        store.put(vec![1, 9], vec![99]).unwrap();

        // snap0 must still see exact v0 state across get, find, find_backward_from, seek_limited_bytes
        assert_eq!(snap0.try_get(&vec![1, 1]), Some(vec![10]));
        assert_eq!(snap0.try_get(&vec![1, 2]), Some(vec![20]));
        assert_eq!(snap0.try_get(&vec![1, 3]), Some(vec![30]));
        assert_eq!(snap0.try_get(&vec![1, 4]), None);
        assert_eq!(snap0.try_get(&vec![1, 9]), None);
        assert_eq!(
            snap0
                .find(Some(&vec![1]), SeekDirection::Forward)
                .collect::<Vec<_>>(),
            vec![
                (vec![1, 1], vec![10]),
                (vec![1, 2], vec![20]),
                (vec![1, 3], vec![30]),
            ]
        );
        assert_eq!(
            snap0
                .find_backward_from(Some(&vec![1]), &vec![1, 2])
                .collect::<Vec<_>>(),
            vec![(vec![1, 2], vec![20]), (vec![1, 1], vec![10])]
        );
        assert_eq!(
            snap0.seek_limited_bytes(Some(&[1]), Some(&[1, 1]), SeekDirection::Forward, 2),
            vec![(vec![1, 2], vec![20]), (vec![1, 3], vec![30])]
        );

        // snap1 must see exact v1 state
        assert_eq!(snap1.try_get(&vec![1, 2]), Some(vec![21]));
        assert_eq!(snap1.try_get(&vec![1, 3]), None);
        assert_eq!(snap1.try_get(&vec![1, 4]), Some(vec![40]));
        assert_eq!(
            snap1
                .find(Some(&vec![1]), SeekDirection::Forward)
                .collect::<Vec<_>>(),
            vec![
                (vec![1, 1], vec![10]),
                (vec![1, 2], vec![21]),
                (vec![1, 4], vec![40]),
            ]
        );

        // Dropping snap0 prunes older undo entries while keeping entries needed by snap1;
        // dropping snap1 empties the undo log completely.
        drop(snap0);
        assert!(!store.inner.read().undo_log.is_empty());
        assert_eq!(snap1.try_get(&vec![1, 2]), Some(vec![21]));
        drop(snap1);
        assert!(store.inner.read().undo_log.is_empty());
        assert!(store.inner.read().snapshot_counts.is_empty());
        assert_eq!(store.head_pin_count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn concurrent_head_pin_snapshots_remain_linearizable_with_commits() {
        let store = Arc::new(MemoryStore::new());
        let mut writer_store = (*store).clone();
        writer_store.put(vec![1], vec![0]).unwrap();
        writer_store.put(vec![2], vec![0]).unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(5));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            let stop_flag = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                b.wait();
                let mut checks = 0u64;
                while !stop_flag.load(Ordering::Relaxed) || checks < 64 {
                    let snap = s.snapshot();
                    let v1 = snap.try_get_bytes(&[1]).unwrap()[0];
                    let v2 = snap.try_get_bytes(&[2]).unwrap()[0];
                    assert_eq!(v1, v2, "snapshot observed torn commit");
                    checks += 1;
                }
                checks
            }));
        }

        barrier.wait();
        for round in 1u8..=200 {
            let mut batch = BTreeMap::new();
            batch.insert(vec![1], Some(vec![round]));
            batch.insert(vec![2], Some(vec![round]));
            store.apply_batch(&batch);
        }
        stop.store(true, Ordering::Relaxed);
        for handle in readers {
            assert!(handle.join().unwrap() >= 64);
        }
        assert!(store.inner.read().undo_log.is_empty());
        assert!(store.inner.read().snapshot_counts.is_empty());
        assert_eq!(store.head_pin_count.load(Ordering::Acquire), 0);
    }
}
