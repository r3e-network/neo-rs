//! MVCC snapshot overlay for [`MdbxStore`].

#![allow(unsafe_code)]

use super::codec::{
    DataTable, MdbxTables, bounded_reverse_interval, classify_data_key, decode_tagged_value,
    prefix_successor,
};
use super::store::MdbxMapMode;
use super::store::{
    MdbxStore, ReadCursor, ScanRange, contains_logical_with_tables, fetch_range_chunk,
    fetch_range_chunk_inner, get_logical_with_tables, seek_limited_from_ro_txn,
    with_logical_with_tables,
};
use crate::error::{StorageError, StorageResult};
use crate::persistence::{
    commit_profile::StoreCommitProfiler,
    providers::static_file::StaticFileStore,
    read_only_store::ReadOnlyStoreGeneric,
    store::Store,
    store_snapshot::{RawScanRows, SnapshotCommitResult, StoreSnapshot, finish_filtered_page},
    write_store::WriteStore,
};
use crate::types::SeekDirection;
use libmdbx::{Database, RO, Transaction};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const SECONDARY_RO_SHARDS: usize = 16;

#[repr(align(64))]
struct SecondaryRoShard(Mutex<Option<Transaction<'static, RO, MdbxMapMode>>>);

static NEXT_THREAD_SHARD: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static THREAD_SHARD_INDEX: usize =
        NEXT_THREAD_SHARD.fetch_add(1, Ordering::Relaxed) & (SECONDARY_RO_SHARDS - 1);
}

/// Point-in-time writable MVCC snapshot over an [`MdbxStore`].
pub struct MdbxSnapshot {
    tx: Mutex<Option<(Transaction<'static, RO, MdbxMapMode>, Instant)>>,
    secondary_txs: OnceLock<Box<[SecondaryRoShard; SECONDARY_RO_SHARDS]>>,
    secondary_unavailable: AtomicBool,
    mvcc_id: AtomicU64,
    tables: MdbxTables,
    pending_changes: Mutex<BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
    has_pending_changes: AtomicBool,
    db: Arc<Database<MdbxMapMode>>,
    store: Arc<MdbxStore>,
    static_files: Arc<StaticFileStore>,
    store_view: Arc<dyn Store>,
    store_token: usize,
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
        db: Arc<Database<MdbxMapMode>>,
        tables: MdbxTables,
        store: Arc<MdbxStore>,
        static_files: Arc<StaticFileStore>,
        tx: Transaction<'_, RO, MdbxMapMode>,
        store_token: usize,
    ) -> Self {
        let mvcc_id = tx.id();
        // SAFETY: `self.db` outlives `self.tx` because `Drop` explicitly takes and drops
        // the `Transaction` inside `self.tx` before `self.db` is dropped.
        let tx_static: Transaction<'static, RO, MdbxMapMode> = unsafe { std::mem::transmute(tx) };
        let store_view: Arc<dyn Store> = Arc::clone(&store) as Arc<dyn Store>;
        Self {
            tx: Mutex::new(Some((tx_static, Instant::now()))),
            secondary_txs: OnceLock::new(),
            secondary_unavailable: AtomicBool::new(false),
            mvcc_id: AtomicU64::new(mvcc_id),
            tables,
            pending_changes: Mutex::new(BTreeMap::new()),
            has_pending_changes: AtomicBool::new(false),
            db,
            store,
            static_files,
            store_view,
            store_token,
            commit_profiler: None,
        }
    }

    #[inline]
    fn current_thread_shard_index() -> usize {
        THREAD_SHARD_INDEX.with(|&idx| idx)
    }

    fn release_secondary_txs(&self) {
        if let Some(shards) = self.secondary_txs.get() {
            for shard in shards.as_ref() {
                let _ = shard.0.lock().take();
            }
        }
    }

    #[inline]
    fn with_ro_txn<R>(&self, f: impl FnOnce(&Transaction<'_, RO, MdbxMapMode>) -> R) -> R {
        if let Some(guard) = self.tx.try_lock() {
            if let Some((txn, _opened_at)) = guard.as_ref() {
                return f(txn);
            }
            drop(guard);
            let fresh = MdbxStore::begin_ro_txn_resilient(&self.db)
                .expect("MDBX begin_ro_txn after release_read_pin");
            return f(&fresh);
        }

        let pinned_id = self.mvcc_id.load(Ordering::SeqCst);
        if pinned_id != 0 && !self.secondary_unavailable.load(Ordering::SeqCst) {
            let shards = self.secondary_txs.get_or_init(|| {
                Box::new(std::array::from_fn(|_| SecondaryRoShard(Mutex::new(None))))
            });
            let idx = Self::current_thread_shard_index();
            let mut slot = shards[idx].0.lock();
            if let Some(ref sec_tx) = *slot {
                if self.mvcc_id.load(Ordering::SeqCst) == pinned_id {
                    return f(sec_tx);
                }
                let _ = slot.take();
            }
            if !self.secondary_unavailable.load(Ordering::SeqCst) {
                match MdbxStore::begin_ro_txn_resilient(&self.db) {
                    Ok(fresh) => {
                        if fresh.id() == pinned_id
                            && self.mvcc_id.load(Ordering::SeqCst) == pinned_id
                            && !self.secondary_unavailable.load(Ordering::SeqCst)
                        {
                            // SAFETY: `self.db` outlives all secondary transactions because `Drop`
                            // clears every slot in `self.secondary_txs` before dropping `self.db`.
                            let sec_static: Transaction<'static, RO, MdbxMapMode> =
                                unsafe { std::mem::transmute(fresh) };
                            *slot = Some(sec_static);
                            // Re-check after publishing into the shard slot so a concurrent
                            // `release_read_pin` never leaves a stale pinned txn stranded.
                            if self.mvcc_id.load(Ordering::SeqCst) != pinned_id
                                || self.secondary_unavailable.load(Ordering::SeqCst)
                            {
                                let _ = slot.take();
                            } else {
                                return f(slot.as_ref().expect("secondary tx just inserted"));
                            }
                        } else {
                            self.secondary_unavailable.store(true, Ordering::SeqCst);
                            drop(fresh);
                        }
                    }
                    Err(_) => {
                        // Reader table full or transient error: fall back cleanly
                        // to the already-open primary RO transaction instead of panicking.
                        self.secondary_unavailable.store(true, Ordering::SeqCst);
                    }
                }
            }
            drop(slot);
        }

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
            self.mvcc_id.store(0, Ordering::SeqCst);
            self.secondary_unavailable.store(true, Ordering::SeqCst);
            let _ = guard.take();
            drop(guard);
            self.release_secondary_txs();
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

    fn pending_range_entries(
        &self,
        key_prefix: Option<&[u8]>,
        upper_exclusive: Option<&[u8]>,
        direction: SeekDirection,
    ) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        if !self.has_pending_changes.load(Ordering::Acquire) {
            return Vec::new();
        }
        let Some((lower, upper)) = compute_range_bounds(key_prefix, upper_exclusive) else {
            return Vec::new();
        };
        let pending = self.pending_changes.lock();
        let range = pending.range::<Vec<u8>, _>((lower, upper));
        match direction {
            SeekDirection::Forward => range.map(|(k, v)| (k.clone(), v.clone())).collect(),
            SeekDirection::Backward => range.rev().map(|(k, v)| (k.clone(), v.clone())).collect(),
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

        // `BTreeMap` iteration is already in exact lexicographic byte order,
        // avoiding a separate sort pass before committing to MDBX.
        let drained: Vec<(Vec<u8>, Option<Vec<u8>>)> = {
            let mut pending = self.pending_changes.lock();
            if pending.is_empty() {
                Vec::new()
            } else {
                std::mem::take(&mut *pending).into_iter().collect()
            }
        };

        if drained.is_empty() {
            if durable {
                self.store.try_flush_durable()?;
            }
            return Ok(());
        }

        let refs: Vec<(&[u8], Option<&[u8]>)> = drained
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_deref()))
            .collect();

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

fn compute_range_bounds(
    prefix: Option<&[u8]>,
    upper_exclusive: Option<&[u8]>,
) -> Option<(Bound<Vec<u8>>, Bound<Vec<u8>>)> {
    if let Some(p) = prefix.filter(|p| !p.is_empty()) {
        let upper_bytes = match (prefix_successor(p), upper_exclusive) {
            (Some(pu), Some(ue)) => Some(if pu.as_slice() <= ue { pu } else { ue.to_vec() }),
            (Some(pu), None) => Some(pu),
            (None, Some(ue)) => Some(ue.to_vec()),
            (None, None) => None,
        };
        if let Some(ref u) = upper_bytes
            && u.as_slice() <= p
        {
            return None;
        }
        let upper = upper_bytes.map_or(Bound::Unbounded, Bound::Excluded);
        Some((Bound::Included(p.to_vec()), upper))
    } else {
        let upper = upper_exclusive.map_or(Bound::Unbounded, |ue| Bound::Excluded(ue.to_vec()));
        Some((Bound::Unbounded, upper))
    }
}

fn compute_seek_bounds(
    prefix: Option<&[u8]>,
    start: Option<&[u8]>,
    direction: SeekDirection,
) -> Option<(Bound<Vec<u8>>, Bound<Vec<u8>>)> {
    let (mut lower, mut upper) = compute_range_bounds(prefix, None)?;
    if let Some(cursor_key) = start {
        match direction {
            SeekDirection::Forward => {
                let tighten = match &lower {
                    Bound::Unbounded => true,
                    Bound::Included(l) => cursor_key >= l.as_slice(),
                    Bound::Excluded(l) => cursor_key > l.as_slice(),
                };
                if tighten {
                    if let Bound::Excluded(ref u) = upper
                        && cursor_key >= u.as_slice()
                    {
                        return None;
                    }
                    lower = Bound::Excluded(cursor_key.to_vec());
                }
            }
            SeekDirection::Backward => {
                let tighten = match &upper {
                    Bound::Unbounded => true,
                    Bound::Excluded(u) => cursor_key < u.as_slice(),
                    Bound::Included(u) => cursor_key <= u.as_slice(),
                };
                if tighten {
                    if let Bound::Included(ref l) = lower
                        && cursor_key <= l.as_slice()
                    {
                        return None;
                    }
                    upper = Bound::Excluded(cursor_key.to_vec());
                }
            }
        }
    }
    Some((lower, upper))
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for MdbxSnapshot {
    #[inline]
    fn store_token(&self) -> usize {
        self.store_token
    }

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
        let prefix = key_prefix.map(Vec::as_slice);
        let db_iter = MdbxBorrowedRangeIter::new(self, prefix, None, direction);
        let dirty = self.pending_range_entries(prefix, None, direction);
        if dirty.is_empty() {
            return Box::new(db_iter);
        }
        Box::new(MdbxMergedRangeIter {
            db: db_iter.peekable(),
            dirty: dirty.into_iter().peekable(),
            direction,
        })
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
        let db_iter =
            MdbxBorrowedRangeIter::new(self, lower_opt, upper.as_deref(), SeekDirection::Backward);
        let dirty =
            self.pending_range_entries(lower_opt, upper.as_deref(), SeekDirection::Backward);
        if dirty.is_empty() {
            return Box::new(db_iter);
        }
        Box::new(MdbxMergedRangeIter {
            db: db_iter.peekable(),
            dirty: dirty.into_iter().peekable(),
            direction: SeekDirection::Backward,
        })
    }
}

struct MdbxMergedRangeIter<'a> {
    db: std::iter::Peekable<MdbxBorrowedRangeIter<'a>>,
    dirty: std::iter::Peekable<std::vec::IntoIter<(Vec<u8>, Option<Vec<u8>>)>>,
    direction: SeekDirection,
}

impl Iterator for MdbxMergedRangeIter<'_> {
    type Item = (Vec<u8>, Vec<u8>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match (self.db.peek(), self.dirty.peek()) {
                (None, None) => return None,
                (Some(_), None) => return self.db.next(),
                (None, Some(_)) => {
                    let (k, v) = self.dirty.next()?;
                    if let Some(val) = v {
                        return Some((k, val));
                    }
                }
                (Some((db_k, _)), Some((dirty_k, _))) => {
                    let ord = match self.direction {
                        SeekDirection::Forward => db_k.as_slice().cmp(dirty_k.as_slice()),
                        SeekDirection::Backward => dirty_k.as_slice().cmp(db_k.as_slice()),
                    };
                    match ord {
                        std::cmp::Ordering::Less => return self.db.next(),
                        std::cmp::Ordering::Equal => {
                            let _ = self.db.next();
                            let (k, v) = self.dirty.next()?;
                            if let Some(val) = v {
                                return Some((k, val));
                            }
                        }
                        std::cmp::Ordering::Greater => {
                            let (k, v) = self.dirty.next()?;
                            if let Some(val) = v {
                                return Some((k, val));
                            }
                        }
                    }
                }
            }
        }
    }
}

struct MdbxBorrowedRangeIter<'a> {
    snapshot: &'a MdbxSnapshot,
    /// Lazily acquired if `snapshot.tx` was released via `release_read_pin_if_older_than`,
    /// preserving single-point MVCC snapshot isolation across all chunks of this scan.
    unpinned_tx: Option<Transaction<'a, RO, MdbxMapMode>>,
    prefix: Option<Vec<u8>>,
    upper_exclusive: Option<Vec<u8>>,
    direction: SeekDirection,
    buffer: std::vec::IntoIter<(Vec<u8>, Vec<u8>)>,
    last_yielded_key: Option<Vec<u8>>,
    exhausted: bool,
    initial_pull: bool,
    next_chunk_limit: usize,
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
            next_chunk_limit: 64,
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
            let cur = self.next_chunk_limit;
            self.next_chunk_limit = (cur.saturating_mul(4)).min(1024);
            cur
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
                let tx_ref = self.unpinned_tx.insert(fresh);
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
    fn benefits_from_prewarm(&self) -> bool {
        true
    }

    fn try_visit_logical_entries(
        &self,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> StorageResult<()>,
    ) -> StorageResult<()> {
        use super::codec::{
            ALL_DATA_TABLES, LEDGER_HASH_IDX_TABLE_NAME, LEDGER_TABLE_NAME, MPT_TABLE_NAME,
            OTHER_TABLE_NAME, STATE_TABLE_NAME, decode_hash_idx_logical_key,
            with_decoded_tagged_value,
        };
        use std::borrow::Cow;

        // Never reopen a released read transaction or export a newer epoch.
        let guard = self.tx.lock();
        let Some((txn, _)) = guard.as_ref().filter(|_| {
            !self.has_pending_changes.load(Ordering::Acquire)
                && self.mvcc_id.load(Ordering::Acquire) != 0
        }) else {
            return Err(StorageError::invalid_operation(
                "logical export requires a clean, pinned MDBX snapshot",
            ));
        };

        // Keep only one tagged row per table and resolve its cold payload once,
        // when that row is the next logical key across all cursors.
        let mut streams = Vec::with_capacity(ALL_DATA_TABLES.len());
        for table in ALL_DATA_TABLES {
            let name = match table {
                DataTable::State => STATE_TABLE_NAME,
                DataTable::LedgerHashIdx => LEDGER_HASH_IDX_TABLE_NAME,
                DataTable::Ledger => LEDGER_TABLE_NAME,
                DataTable::Mpt => MPT_TABLE_NAME,
                DataTable::Other => OTHER_TABLE_NAME,
            };
            let scan_error = move |err| {
                StorageError::backend(format!("MDBX logical export of {table:?} failed: {err}"))
            };
            let dbi = txn.open_table(name).map_err(scan_error)?;
            let cursor = txn.cursor(&dbi).map_err(scan_error)?;
            let mut rows = cursor
                .into_iter_start::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                .map(move |row| {
                    let (mut key, tagged) = row.map_err(scan_error)?;
                    if table == DataTable::LedgerHashIdx {
                        if key.len() != 4 {
                            return Err(StorageError::serialization(
                                "invalid MDBX height key length during logical export",
                            ));
                        }
                        key = Cow::Owned(decode_hash_idx_logical_key(&key).to_vec());
                    }
                    if classify_data_key(&key) != table {
                        return Err(StorageError::serialization(format!(
                            "misrouted key in MDBX {table:?} during logical export"
                        )));
                    }
                    Ok((key, tagged))
                });
            if let Some((key, tagged)) = rows.next().transpose()? {
                streams.push((key, tagged, rows));
            }
        }
        while let Some(index) = (0..streams.len()).min_by_key(|&i| &streams[i].0) {
            let (key, tagged, rows) = &mut streams[index];
            with_decoded_tagged_value(tagged, &self.static_files, |value| visit(key, value))??;
            if let Some((next_key, next_value)) = rows.next().transpose()? {
                *key = next_key;
                *tagged = next_value;
            } else {
                drop(streams.swap_remove(index));
            }
        }
        Ok(())
    }

    fn scan_plain_contract_state(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut entries = self.with_ro_txn(|txn| {
            let mut out = Vec::new();
            let mut cursor = ReadCursor::open(txn, self.tables.state);
            let mut item = cursor.first();
            while let Some((phys_key, tagged)) = item {
                match decode_tagged_value(tagged, &self.static_files) {
                    Ok(value) => out.push((phys_key.to_vec(), value)),
                    Err(crate::error::StorageError::KeyNotFound { .. }) => {}
                    Err(err) => {
                        panic!(
                            "fatal MDBX storage corruption while scanning plain contract state: {err}"
                        );
                    }
                }
                item = cursor.next();
            }
            out
        });
        if self.has_pending_changes.load(Ordering::Acquire) {
            let pending = self.pending_changes.lock();
            if !pending.is_empty() {
                let mut map: BTreeMap<Vec<u8>, Vec<u8>> = entries.into_iter().collect();
                for (key, value) in pending.iter() {
                    if classify_data_key(key) != DataTable::State {
                        continue;
                    }
                    match value {
                        Some(v) => {
                            map.insert(key.clone(), v.clone());
                        }
                        None => {
                            map.remove(key);
                        }
                    }
                }
                entries = map.into_iter().collect();
            }
        }
        entries
    }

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

    fn has_record_bytes(&self, key: &[u8]) -> bool {
        if self.has_pending_changes.load(Ordering::Acquire)
            && let Some(value) = self.pending_changes.lock().get(key)
        {
            return value.is_some();
        }
        self.with_ro_txn(|txn| {
            contains_logical_with_tables(txn.txn().0, self.tables, key, &self.static_files)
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
            with_logical_with_tables(txn.txn().0, self.tables, key, &self.static_files, |bytes| {
                visitor(bytes);
            })
            .is_some()
        })
    }

    fn try_multi_get_bytes(&self, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let has_pending = self.has_pending_changes.load(Ordering::Acquire);
        if keys.len() >= 16 {
            let mut out = vec![None; keys.len()];
            if !has_pending {
                let mut order: Vec<(DataTable, &[u8], usize)> = keys
                    .iter()
                    .enumerate()
                    .map(|(idx, &key)| (classify_data_key(key), key, idx))
                    .collect();
                order.sort_unstable_by(|a, b| (a.0 as u8, a.1).cmp(&(b.0 as u8, b.1)));
                self.with_ro_txn(|txn| {
                    super::store::multi_get_logical_sorted(
                        txn,
                        self.tables,
                        &self.static_files,
                        &order,
                        &mut out,
                    );
                });
                return out;
            }
            let pending = self.pending_changes.lock();
            let mut order: Vec<(DataTable, &[u8], usize)> = Vec::with_capacity(keys.len());
            for (idx, &key) in keys.iter().enumerate() {
                if let Some(entry) = pending.get(key) {
                    out[idx] = entry.clone();
                } else {
                    order.push((classify_data_key(key), key, idx));
                }
            }
            order.sort_unstable_by(|a, b| (a.0 as u8, a.1).cmp(&(b.0 as u8, b.1)));
            self.with_ro_txn(|txn| {
                super::store::multi_get_logical_sorted(
                    txn,
                    self.tables,
                    &self.static_files,
                    &order,
                    &mut out,
                );
            });
            return out;
        }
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

    fn find_all_bytes(
        &self,
        prefix: Option<&[u8]>,
        direction: SeekDirection,
    ) -> crate::persistence::store_snapshot::RawScanRows {
        if self.has_pending_changes.load(Ordering::Acquire) {
            let owned_prefix = prefix.map(<[u8]>::to_vec);
            return self.find(owned_prefix.as_ref(), direction).collect();
        }
        self.with_ro_txn(|txn| {
            fetch_range_chunk(
                txn,
                self.tables,
                &self.static_files,
                prefix,
                None,
                direction,
                None,
                usize::MAX,
            )
            .0
        })
    }

    fn store(&self) -> Arc<dyn Store> {
        Arc::clone(&self.store_view)
    }

    fn release_read_pin(&self) {
        let mut guard = self.tx.lock();
        self.mvcc_id.store(0, Ordering::SeqCst);
        self.secondary_unavailable.store(true, Ordering::SeqCst);
        let _ = guard.take();
        drop(guard);
        self.release_secondary_txs();
    }

    fn ro_txn_age(&self) -> Option<Duration> {
        MdbxSnapshot::ro_txn_age(self)
    }

    fn release_read_pin_if_older_than(&self, max_age: Duration) -> bool {
        MdbxSnapshot::release_read_pin_if_older_than(self, max_age)
    }

    fn try_prepare_read(&self) -> StorageResult<()> {
        let mut guard = self.tx.lock();
        if guard.is_some() {
            return Ok(());
        }
        let fresh = MdbxStore::begin_ro_txn_resilient(&self.db)
            .map_err(|err| StorageError::backend(format!("MDBX begin_ro_txn failed: {err}")))?;
        // SAFETY: `self.db` outlives `self.tx` because `Drop` explicitly takes and drops
        // the `Transaction` inside `self.tx` before `self.db` is dropped.
        let tx_static: Transaction<'static, RO, MdbxMapMode> =
            unsafe { std::mem::transmute(fresh) };
        *guard = Some((tx_static, Instant::now()));
        Ok(())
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

        // Fast bounded range merge over ordered `pending_changes`:
        // walk strictly in `direction` and stop as soon as `limit` live puts
        // have been gathered, keeping per-page work O(limit + deletes_before_cutoff)
        // instead of cloning every remaining dirty entry under the prefix.
        let (matching_puts, matching_deletes) = {
            let Some((lower, upper)) = compute_seek_bounds(key_prefix, start, direction) else {
                return Vec::new();
            };
            let pending = self.pending_changes.lock();
            let mut puts = BTreeMap::<Vec<u8>, Vec<u8>>::new();
            let mut deletes = BTreeMap::<Vec<u8>, ()>::new();
            let range = pending.range::<Vec<u8>, _>((lower, upper));
            match direction {
                SeekDirection::Forward => {
                    for (k, v) in range {
                        match v {
                            Some(val) => {
                                puts.insert(k.clone(), val.clone());
                                if puts.len() >= limit {
                                    break;
                                }
                            }
                            None => {
                                deletes.insert(k.clone(), ());
                            }
                        }
                    }
                }
                SeekDirection::Backward => {
                    for (k, v) in range.rev() {
                        match v {
                            Some(val) => {
                                puts.insert(k.clone(), val.clone());
                                if puts.len() >= limit {
                                    break;
                                }
                            }
                            None => {
                                deletes.insert(k.clone(), ());
                            }
                        }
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

    fn seek_filtered_backward_bytes(
        &self,
        prefix: &[u8],
        before: &mut Vec<u8>,
        limit: usize,
        keep: &dyn Fn(&[u8]) -> bool,
    ) -> (RawScanRows, bool) {
        let rows = if self.mvcc_epoch().is_some() {
            self.with_ro_txn(|tx| {
                let range = ScanRange {
                    prefix: Some(prefix),
                    upper_exclusive: None,
                    direction: SeekDirection::Backward,
                    cursor: Some(before),
                };
                fetch_range_chunk_inner(tx, self.tables, &self.static_files, range, limit, keep).0
            })
        } else {
            self.seek_limited_bytes(Some(prefix), Some(before), SeekDirection::Backward, limit)
        };
        finish_filtered_page(rows, before, limit, keep)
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
        // Explicitly release all MVCC read transactions before dropping `self.db`.
        if let Some(shards) = self.secondary_txs.get_mut() {
            for shard in shards.as_mut() {
                let _ = shard.0.get_mut().take();
            }
        }
        let _ = self.tx.get_mut().take();
        let _ = &self.db;
    }
}
