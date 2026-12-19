//! MVCC snapshot overlay for [`MdbxStore`].

#![allow(unsafe_code)]

use super::codec::{
    MdbxTables, bounded_reverse_interval, decode_tagged_value, tables_for_prefix, with_logical_key,
};
use super::store::{
    MdbxStore, ReadCursor, fetch_range_chunk, get_logical_with_tables, seek_limited_from_ro_txn,
    with_logical_with_tables,
};
use crate::error::StorageResult;
use crate::persistence::{
    commit_profile::StoreCommitProfiler,
    data_cache::trackable::FastStorageHashBuilder,
    providers::static_file::StaticFileStore,
    read_only_store::ReadOnlyStoreGeneric,
    store::Store,
    store_snapshot::{SnapshotCommitResult, StoreSnapshot},
    write_store::WriteStore,
};
use crate::types::SeekDirection;
use hashbrown::HashMap as FastHashMap;
use libmdbx::{Database, NoWriteMap, RO, Transaction};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Point-in-time writable MVCC snapshot over an [`MdbxStore`].
pub struct MdbxSnapshot {
    tx: Mutex<Option<(Transaction<'static, RO, NoWriteMap>, Instant)>>,
    mvcc_id: AtomicU64,
    tables: MdbxTables,
    pending_changes: Mutex<FastHashMap<Vec<u8>, Option<Vec<u8>>, FastStorageHashBuilder>>,
    has_pending_changes: AtomicBool,
    db: Arc<Database<NoWriteMap>>,
    store: Arc<MdbxStore>,
    static_files: Arc<StaticFileStore>,
    store_view: Arc<dyn Store>,
    commit_profiler: Option<Arc<dyn StoreCommitProfiler>>,
}

impl std::fmt::Debug for MdbxSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MdbxSnapshot")
            .field(
                "has_pending_changes",
                &self.has_pending_changes.load(Ordering::Relaxed),
            )
            .field("has_commit_profiler", &self.commit_profiler.is_some())
            .finish_non_exhaustive()
    }
}

impl MdbxSnapshot {
    pub(crate) fn new(
        db: Arc<Database<NoWriteMap>>,
        tables: MdbxTables,
        store: Arc<MdbxStore>,
        static_files: Arc<StaticFileStore>,
        tx: Transaction<'_, RO, NoWriteMap>,
    ) -> Self {
        let mvcc_id = tx.id();
        // SAFETY: `self.db` outlives `self.tx` because `Drop` explicitly takes and drops
        // the `Transaction` inside `self.tx` before `self.db` is dropped.
        let tx_static: Transaction<'static, RO, NoWriteMap> = unsafe { std::mem::transmute(tx) };
        let store_view: Arc<dyn Store> = Arc::clone(&store) as Arc<dyn Store>;
        Self {
            tx: Mutex::new(Some((tx_static, Instant::now()))),
            mvcc_id: AtomicU64::new(mvcc_id),
            tables,
            pending_changes: Mutex::new(FastHashMap::with_hasher(FastStorageHashBuilder)),
            has_pending_changes: AtomicBool::new(false),
            db,
            store,
            static_files,
            store_view,
            commit_profiler: None,
        }
    }

    #[inline]
    fn with_ro_txn<R>(&self, f: impl FnOnce(&Transaction<'_, RO, NoWriteMap>) -> R) -> R {
        let guard = self.tx.lock();
        if let Some((txn, _opened_at)) = guard.as_ref() {
            f(txn)
        } else {
            drop(guard);
            let fresh = MdbxStore::begin_ro_txn_resilient(&self.db)
                .expect("MDBX begin_ro_txn after release_read_pin");
            f(&fresh)
        }
    }

    /// Returns how long the pinned MVCC read-only transaction has been held,
    /// or `None` if already released.
    #[must_use]
    pub fn ro_txn_age(&self) -> Option<Duration> {
        self.tx.lock().as_ref().map(|(_, opened)| opened.elapsed())
    }

    /// Releases the pinned MVCC read-only transaction if it has been held at
    /// least `max_age`, preventing long-lived RPC readers from blocking MDBX
    /// page reclamation and causing `MDBX_MAP_FULL` freelist bloat.
    ///
    /// Returns `true` if a pinned transaction was released.
    pub fn release_read_pin_if_older_than(&self, max_age: Duration) -> bool {
        let mut guard = self.tx.lock();
        if let Some((_, opened)) = guard.as_ref()
            && opened.elapsed() >= max_age
        {
            let _ = guard.take();
            self.mvcc_id.store(0, Ordering::Release);
            return true;
        }
        false
    }

    fn pending_change(&self, key: &[u8]) -> Option<Option<Vec<u8>>> {
        if !self.has_pending_changes.load(Ordering::Acquire) {
            return None;
        }
        self.pending_changes.lock().get(key).cloned()
    }

    fn scan_tx_bounded(
        &self,
        key_prefix: Option<&[u8]>,
        upper_exclusive: Option<&[u8]>,
        direction: SeekDirection,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut merged = BTreeMap::<Vec<u8>, Vec<u8>>::new();
        self.with_ro_txn(|tx_ref| {
            let selected = tables_for_prefix(key_prefix);
            for &table in selected.as_slice() {
                let cursor = ReadCursor::open(tx_ref.txn().0, self.tables.dbi(table));
                let mut item = if table == super::codec::DataTable::LedgerHashIdx {
                    match key_prefix.filter(|p| !p.is_empty()) {
                        Some(p) => match super::codec::hash_idx_lower_inclusive(p) {
                            Some(h) => cursor.set_range(&h.to_ne_bytes()),
                            None => None,
                        },
                        None => cursor.first(),
                    }
                } else {
                    match key_prefix.filter(|p| !p.is_empty()) {
                        Some(p) => cursor.set_range(p),
                        None => cursor.first(),
                    }
                };
                while let Some((phys_key, tagged)) = item {
                    let mut stop = false;
                    let mut key_out = None;
                    with_logical_key(table, phys_key, |key| {
                        if let Some(p) = key_prefix
                            && !p.is_empty()
                            && !key.starts_with(p)
                        {
                            stop = true;
                            return;
                        }
                        if let Some(u) = upper_exclusive
                            && key >= u
                        {
                            stop = true;
                            return;
                        }
                        key_out = Some(key.to_vec());
                    });
                    if stop {
                        break;
                    }
                    let val = decode_tagged_value(tagged, &self.static_files).expect("decode");
                    merged.insert(key_out.expect("key"), val);
                    item = cursor.next();
                }
            }
        });

        if self.has_pending_changes.load(Ordering::Acquire) {
            let pending = self.pending_changes.lock();
            for (k, v) in pending.iter() {
                if let Some(p) = key_prefix
                    && !k.starts_with(p)
                {
                    continue;
                }
                if let Some(u) = upper_exclusive
                    && k.as_slice() >= u
                {
                    continue;
                }
                match v {
                    Some(bytes) => {
                        merged.insert(k.clone(), bytes.clone());
                    }
                    None => {
                        merged.remove(k);
                    }
                }
            }
        }

        match direction {
            SeekDirection::Forward => merged.into_iter().collect(),
            SeekDirection::Backward => merged.into_iter().rev().collect(),
        }
    }

    fn commit_internal(&mut self, durable: bool) -> SnapshotCommitResult {
        let profiler = self.commit_profiler.as_deref();
        if !self.has_pending_changes.swap(false, Ordering::AcqRel) {
            if durable {
                self.store.try_flush_durable()?;
            }
            return Ok(());
        }

        let drained: Vec<(Vec<u8>, Option<Vec<u8>>)> = {
            let mut pending = self.pending_changes.lock();
            if pending.is_empty() {
                Vec::new()
            } else {
                pending.drain().collect()
            }
        };

        if drained.is_empty() {
            if durable {
                self.store.try_flush_durable()?;
            }
            return Ok(());
        }

        let mut refs: Vec<(&[u8], Option<&[u8]>)> = drained
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_deref()))
            .collect();
        refs.sort_unstable_by_key(|(lhs, _)| *lhs);

        if let Err(err) = self.store.apply_sorted_mutations(&refs, durable, profiler) {
            let mut pending = self.pending_changes.lock();
            for (k, v) in drained {
                pending.entry(k).or_insert(v);
            }
            self.has_pending_changes.store(true, Ordering::Release);
            return Err(err);
        }
        Ok(())
    }
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for MdbxSnapshot {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        self.try_get_bytes(key.as_slice())
    }

    fn try_multi_get(&self, keys: &[Vec<u8>]) -> Vec<Option<Vec<u8>>> {
        let refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        self.try_multi_get_bytes(&refs)
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        if !self.has_pending_changes.load(Ordering::Acquire) {
            return Box::new(MdbxBorrowedRangeIter::new(
                self,
                key_prefix.map(Vec::as_slice),
                None,
                direction,
            ));
        }
        let entries = self.scan_tx_bounded(key_prefix.map(Vec::as_slice), None, direction);
        Box::new(entries.into_iter())
    }

    fn find_backward_from(
        &self,
        key_prefix: Option<&Vec<u8>>,
        upper_bound_prefix: &Vec<u8>,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        let Some((lower, upper)) =
            bounded_reverse_interval(key_prefix.map(Vec::as_slice), upper_bound_prefix.as_slice())
        else {
            return Box::new(std::iter::empty());
        };
        let lower_opt = (!lower.is_empty()).then_some(lower.as_slice());
        if !self.has_pending_changes.load(Ordering::Acquire) {
            return Box::new(MdbxBorrowedRangeIter::new(
                self,
                lower_opt,
                upper.as_deref(),
                SeekDirection::Backward,
            ));
        }
        let entries = self.scan_tx_bounded(lower_opt, upper.as_deref(), SeekDirection::Backward);
        Box::new(entries.into_iter())
    }
}

struct MdbxBorrowedRangeIter<'a> {
    snapshot: &'a MdbxSnapshot,
    /// Lazily acquired if `snapshot.tx` was released via `release_read_pin_if_older_than`,
    /// preserving single-point MVCC snapshot isolation across all chunks of this scan.
    unpinned_tx: Option<Transaction<'static, RO, NoWriteMap>>,
    prefix: Option<Vec<u8>>,
    upper_exclusive: Option<Vec<u8>>,
    direction: SeekDirection,
    buffer: std::vec::IntoIter<(Vec<u8>, Vec<u8>)>,
    last_yielded_key: Option<Vec<u8>>,
    exhausted: bool,
    initial_pull: bool,
}

impl<'a> MdbxBorrowedRangeIter<'a> {
    fn new(
        snapshot: &'a MdbxSnapshot,
        prefix: Option<&[u8]>,
        upper_exclusive: Option<&[u8]>,
        direction: SeekDirection,
    ) -> Self {
        Self {
            snapshot,
            unpinned_tx: None,
            prefix: prefix.filter(|p| !p.is_empty()).map(<[u8]>::to_vec),
            upper_exclusive: upper_exclusive.map(<[u8]>::to_vec),
            direction,
            buffer: Vec::new().into_iter(),
            last_yielded_key: None,
            exhausted: false,
            initial_pull: true,
        }
    }

    fn refill(&mut self) {
        if self.exhausted {
            return;
        }
        let chunk_limit = if self.initial_pull {
            self.initial_pull = false;
            1
        } else {
            64
        };
        let (rows, exhausted) = if let Some(tx) = self.unpinned_tx.as_ref() {
            fetch_range_chunk(
                tx,
                self.snapshot.tables,
                &self.snapshot.static_files,
                self.prefix.as_deref(),
                self.upper_exclusive.as_deref(),
                self.direction,
                self.last_yielded_key.as_deref(),
                chunk_limit,
            )
        } else {
            let guard = self.snapshot.tx.lock();
            if let Some((tx, _opened_at)) = guard.as_ref() {
                fetch_range_chunk(
                    tx,
                    self.snapshot.tables,
                    &self.snapshot.static_files,
                    self.prefix.as_deref(),
                    self.upper_exclusive.as_deref(),
                    self.direction,
                    self.last_yielded_key.as_deref(),
                    chunk_limit,
                )
            } else {
                drop(guard);
                let fresh = MdbxStore::begin_ro_txn_resilient(&self.snapshot.db)
                    .expect("MDBX begin_ro_txn for unpinned snapshot iterator");
                // SAFETY: `self.snapshot.db` is held alive by `self.snapshot: &'a MdbxSnapshot`
                // and `Drop` explicitly drops `unpinned_tx` before the iterator finishes.
                let tx_static: Transaction<'static, RO, NoWriteMap> =
                    unsafe { std::mem::transmute(fresh) };
                let tx_ref = self.unpinned_tx.insert(tx_static);
                fetch_range_chunk(
                    tx_ref,
                    self.snapshot.tables,
                    &self.snapshot.static_files,
                    self.prefix.as_deref(),
                    self.upper_exclusive.as_deref(),
                    self.direction,
                    self.last_yielded_key.as_deref(),
                    chunk_limit,
                )
            }
        };
        self.exhausted = exhausted;
        if let Some((last_key, _)) = rows.last() {
            self.last_yielded_key = Some(last_key.clone());
        }
        self.buffer = rows.into_iter();
    }
}

impl Drop for MdbxBorrowedRangeIter<'_> {
    fn drop(&mut self) {
        let _ = self.unpinned_tx.take();
    }
}

impl Iterator for MdbxBorrowedRangeIter<'_> {
    type Item = (Vec<u8>, Vec<u8>);

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(next_item) = self.buffer.next() {
            return Some(next_item);
        }
        if self.exhausted {
            return None;
        }
        self.refill();
        self.buffer.next()
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for MdbxSnapshot {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        self.pending_changes.lock().insert(key, None);
        self.has_pending_changes.store(true, Ordering::Release);
        Ok(())
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        self.pending_changes.lock().insert(key, Some(value));
        self.has_pending_changes.store(true, Ordering::Release);
        Ok(())
    }
}

impl StoreSnapshot for MdbxSnapshot {
    fn mvcc_epoch(&self) -> Option<u64> {
        if self.has_pending_changes.load(Ordering::Acquire) {
            return None;
        }
        let id = self.mvcc_id.load(Ordering::Acquire);
        (id != 0).then_some(id)
    }

    fn try_get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(pending) = self.pending_change(key) {
            return pending;
        }
        self.with_ro_txn(|txn| {
            get_logical_with_tables(txn.txn().0, self.tables, key, &self.static_files)
        })
    }

    fn with_raw_value_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        if self.has_pending_changes.load(Ordering::Acquire) {
            let pending = self.pending_changes.lock();
            if let Some(entry) = pending.get(key) {
                return match entry.as_deref() {
                    Some(bytes) => {
                        visitor(bytes);
                        true
                    }
                    None => false,
                };
            }
        }
        self.with_ro_txn(|txn| {
            with_logical_with_tables(
                txn.txn().0,
                self.tables,
                key,
                &self.static_files,
                |bytes| {
                    visitor(bytes);
                },
            )
            .is_some()
        })
    }

    fn try_multi_get_bytes(&self, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let has_pending = self.has_pending_changes.load(Ordering::Acquire);
        if !has_pending {
            return self.with_ro_txn(|txn| {
                let txn_raw = txn.txn().0;
                keys.iter()
                    .map(|key| {
                        get_logical_with_tables(txn_raw, self.tables, key, &self.static_files)
                    })
                    .collect()
            });
        }

        let pending = self.pending_changes.lock();
        self.with_ro_txn(|txn| {
            let txn_raw = txn.txn().0;
            keys.iter()
                .map(|&key| {
                    if let Some(entry) = pending.get(key) {
                        return entry.clone();
                    }
                    get_logical_with_tables(txn_raw, self.tables, key, &self.static_files)
                })
                .collect()
        })
    }

    fn store(&self) -> Arc<dyn Store> {
        Arc::clone(&self.store_view)
    }

    fn release_read_pin(&self) {
        let _ = self.tx.lock().take();
        self.mvcc_id.store(0, Ordering::Release);
    }

    fn ro_txn_age(&self) -> Option<Duration> {
        MdbxSnapshot::ro_txn_age(self)
    }

    fn release_read_pin_if_older_than(&self, max_age: Duration) -> bool {
        MdbxSnapshot::release_read_pin_if_older_than(self, max_age)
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
        if !self.has_pending_changes.load(Ordering::Acquire) {
            return self.with_ro_txn(|tx| {
                seek_limited_from_ro_txn(
                    tx,
                    self.tables,
                    &self.static_files,
                    key_prefix,
                    start,
                    direction,
                    limit,
                )
            });
        }

        // Fast bounded merge: count matching pending deletes so we request at most
        // `limit + matching_deletes` rows from MDBX without scanning the whole prefix.
        let (matching_puts, matching_deletes) = {
            let pending = self.pending_changes.lock();
            let mut puts = BTreeMap::<Vec<u8>, Vec<u8>>::new();
            let mut deletes = BTreeMap::<Vec<u8>, ()>::new();
            for (k, v) in pending.iter() {
                if let Some(p) = key_prefix
                    && !k.starts_with(p)
                {
                    continue;
                }
                if let Some(cursor_key) = start {
                    let inside = match direction {
                        SeekDirection::Forward => k.as_slice() > cursor_key,
                        SeekDirection::Backward => k.as_slice() < cursor_key,
                    };
                    if !inside {
                        continue;
                    }
                }
                match v {
                    Some(val) => {
                        puts.insert(k.clone(), val.clone());
                    }
                    None => {
                        deletes.insert(k.clone(), ());
                    }
                }
            }
            (puts, deletes)
        };

        let db_fetch_limit = limit.saturating_add(matching_deletes.len());
        let committed = self.with_ro_txn(|tx| {
            seek_limited_from_ro_txn(
                tx,
                self.tables,
                &self.static_files,
                key_prefix,
                start,
                direction,
                db_fetch_limit,
            )
        });

        let mut merged = BTreeMap::<Vec<u8>, Vec<u8>>::new();
        for (k, v) in committed {
            if !matching_deletes.contains_key(&k) {
                merged.insert(k, v);
            }
        }
        for (k, v) in matching_puts {
            merged.insert(k, v);
        }

        match direction {
            SeekDirection::Forward => merged.into_iter().take(limit).collect(),
            SeekDirection::Backward => merged.into_iter().rev().take(limit).collect(),
        }
    }

    fn try_commit(&mut self) -> SnapshotCommitResult {
        self.commit_internal(false)
    }

    fn set_commit_profiler(&mut self, profiler: Option<Arc<dyn StoreCommitProfiler>>) {
        self.commit_profiler = profiler;
    }

    fn try_commit_durable(&mut self) -> SnapshotCommitResult {
        self.commit_internal(true)
    }
}

impl Drop for MdbxSnapshot {
    fn drop(&mut self) {
        // Explicitly release the MVCC read transaction before dropping `self.db`.
        let _ = self.tx.get_mut().take();
        let _ = &self.db;
    }
}
