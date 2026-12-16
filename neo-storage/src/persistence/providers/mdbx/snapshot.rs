//! MVCC snapshot overlay for [`MdbxStore`].

use super::codec::{DATA_TABLE_NAME, bounded_reverse_interval, decode_tagged_value};
use super::store::{MdbxStore, fetch_range_chunk, get_raw_with_dbi, seek_limited_from_ro_txn};
use crate::error::StorageResult;
use crate::persistence::{
    commit_profile::StoreCommitProfiler,
    data_cache::trackable::FastStorageHashBuilder,
    providers::static_file::StaticFileStore,
    read_only_store::ReadOnlyStoreGeneric,
    seek_direction::SeekDirection,
    store::Store,
    store_snapshot::{SnapshotCommitResult, StoreSnapshot},
    write_store::WriteStore,
};
use hashbrown::HashMap as FastHashMap;
use libmdbx::{Database, NoWriteMap, RO, Transaction};
use parking_lot::Mutex;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Point-in-time writable MVCC snapshot over an [`MdbxStore`].
pub struct MdbxSnapshot {
    tx: ManuallyDrop<Transaction<'static, RO, NoWriteMap>>,
    tx_read_lock: Mutex<()>,
    data_dbi: mdbx_sys::MDBX_dbi,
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
        data_dbi: mdbx_sys::MDBX_dbi,
        store: Arc<MdbxStore>,
        static_files: Arc<StaticFileStore>,
        tx: Transaction<'_, RO, NoWriteMap>,
    ) -> Self {
        // SAFETY: `self.db` outlives `self.tx` because `Drop` explicitly drops
        // `self.tx` before `self.db`.
        let tx_static: Transaction<'static, RO, NoWriteMap> = unsafe { std::mem::transmute(tx) };
        let store_view: Arc<dyn Store> = Arc::clone(&store) as Arc<dyn Store>;
        Self {
            tx: ManuallyDrop::new(tx_static),
            tx_read_lock: Mutex::new(()),
            data_dbi,
            pending_changes: Mutex::new(FastHashMap::with_hasher(FastStorageHashBuilder)),
            has_pending_changes: AtomicBool::new(false),
            db,
            store,
            static_files,
            store_view,
            commit_profiler: None,
        }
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
        {
            let _guard = self.tx_read_lock.lock();
            let tx_ref: &Transaction<'_, RO, NoWriteMap> = &self.tx;
            let data_tbl = tx_ref.open_table(DATA_TABLE_NAME).expect("open data table");
            let mut cursor = tx_ref.cursor(&data_tbl).expect("open cursor");

            let mut item = match key_prefix {
                Some(p) if !p.is_empty() => cursor
                    .set_range::<Cow<'_, [u8]>, Cow<'_, [u8]>>(p)
                    .expect("set_range"),
                _ => cursor
                    .first::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                    .expect("first"),
            };
            while let Some((key, tagged)) = item {
                if let Some(p) = key_prefix
                    && !p.is_empty()
                    && !key.starts_with(p)
                {
                    break;
                }
                if let Some(u) = upper_exclusive
                    && key.as_ref() >= u
                {
                    break;
                }
                let val = decode_tagged_value(&tagged, &self.static_files).expect("decode");
                merged.insert(key.into_owned(), val);
                item = cursor.next::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("next");
            }
        }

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
        let (rows, exhausted) = {
            let _guard = self.snapshot.tx_read_lock.lock();
            fetch_range_chunk(
                &self.snapshot.tx,
                &self.snapshot.static_files,
                self.prefix.as_deref(),
                self.upper_exclusive.as_deref(),
                self.direction,
                self.last_yielded_key.as_deref(),
                chunk_limit,
            )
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
    fn try_get_bytes(&self, key: &[u8]) -> Option<Vec<u8>> {
        if let Some(pending) = self.pending_change(key) {
            return pending;
        }
        let _guard = self.tx_read_lock.lock();
        let txn_raw = self.tx.txn().0;
        get_raw_with_dbi(txn_raw, self.data_dbi, key, &self.static_files)
    }

    fn try_multi_get_bytes(&self, keys: &[&[u8]]) -> Vec<Option<Vec<u8>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let has_pending = self.has_pending_changes.load(Ordering::Acquire);
        if !has_pending {
            let _guard = self.tx_read_lock.lock();
            let txn_raw = self.tx.txn().0;
            return keys
                .iter()
                .map(|key| get_raw_with_dbi(txn_raw, self.data_dbi, key, &self.static_files))
                .collect();
        }

        let pending = self.pending_changes.lock();
        let _guard = self.tx_read_lock.lock();
        let txn_raw = self.tx.txn().0;
        keys.iter()
            .map(|&key| {
                if let Some(entry) = pending.get(key) {
                    return entry.clone();
                }
                get_raw_with_dbi(txn_raw, self.data_dbi, key, &self.static_files)
            })
            .collect()
    }

    fn store(&self) -> Arc<dyn Store> {
        Arc::clone(&self.store_view)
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
            let _guard = self.tx_read_lock.lock();
            return seek_limited_from_ro_txn(
                &self.tx,
                &self.static_files,
                key_prefix,
                start,
                direction,
                limit,
            );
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
        let committed = {
            let _guard = self.tx_read_lock.lock();
            seek_limited_from_ro_txn(
                &self.tx,
                &self.static_files,
                key_prefix,
                start,
                direction,
                db_fetch_limit,
            )
        };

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
        // SAFETY: Drop the MVCC read transaction before releasing `self.db`.
        unsafe {
            ManuallyDrop::drop(&mut self.tx);
        }
        let _ = &self.db;
    }
}
