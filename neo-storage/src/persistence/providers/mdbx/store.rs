//! Hybrid `MDBX` + [`StaticFileStore`] `Store` implementation.

use super::codec::{
    DATA_TABLE_NAME, META_KEY_STATIC_HEAD, META_KEY_VERSION, META_TABLE_NAME, SCHEMA_VERSION,
    TAG_INLINE, TAG_STATIC_REF, bounded_reverse_interval, decode_tagged_value, logical_value_len,
    prefix_successor,
};
use super::config::{MdbxConfig, MdbxSyncProfile, TieringPolicy};
use super::snapshot::MdbxSnapshot;
use crate::error::{StorageError, StorageResult};
use crate::persistence::{
    commit_profile::{StoreCommitProfiler, StoreCommitStage, StoreCommitTimer},
    providers::static_file::{StaticFileHead, StaticFileRef, StaticFileStore},
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    seek_direction::SeekDirection,
    store::{OnNewSnapshotDelegate, SnapshotHandlers, Store, StoreKeySpace, StoreKeySpaceReport},
    store_snapshot::StoreSnapshot,
    write_store::WriteStore,
};
use crate::types::{StorageItem, StorageKey};
use libmdbx::{
    Database, DatabaseOptions, Mode, NoWriteMap, PageSize, RO, ReadWriteOptions, SyncMode,
    TableFlags, Transaction, WriteFlags,
};
use parking_lot::Mutex;
use std::borrow::Cow;
use std::ffi::{c_int, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Runtime statistics describing hot/cold tier distribution for [`MdbxStore`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MdbxTierStats {
    /// Number of write entries routed inline into the hot `MDBX` B+Tree.
    pub inline_entries_written: u64,
    /// Number of write entries offloaded into the cold [`StaticFileStore`].
    pub cold_entries_written: u64,
    /// Current on-disk bytes occupied by cold segment files.
    pub static_file_bytes: u64,
}

/// Reusable scratch buffers serialized under `write_lock` to keep batch commits
/// free of per-key heap allocations.
#[derive(Default)]
pub(crate) struct CommitScratch {
    key_arena: Vec<u8>,
    val_buf: Vec<u8>,
    cold_indices: Vec<usize>,
    spans: Vec<TrackedSpan>,
}

#[derive(Clone, Copy)]
struct TrackedSpan {
    raw_put_idx: usize,
    offset: usize,
    len: usize,
    is_raw_put: bool,
    value_len: usize,
    value_ptr: Option<*const u8>,
}

// SAFETY: Pointers inside `TrackedSpan` borrow `&[u8]` slices valid only during the
// synchronous call frame of `commit_tracked_and_raw_entries_impl`, cleared before return.
unsafe impl Send for TrackedSpan {}

/// Hybrid tiered [`Store`] combining an `MDBX` B+Tree index/hot-state tier with
/// an append-only [`StaticFileStore`] cold payload tier.
pub struct MdbxStore {
    path: PathBuf,
    db: Arc<Database<NoWriteMap>>,
    data_dbi: mdbx_sys::MDBX_dbi,
    static_files: Arc<StaticFileStore>,
    tiering: TieringPolicy,
    opening_sync_profile: MdbxSyncProfile,
    active_sync_profile: Arc<Mutex<MdbxSyncProfile>>,
    write_lock: Arc<Mutex<CommitScratch>>,
    snapshot_handlers: SnapshotHandlers,
    state_generation: Arc<AtomicU64>,
    dirty_since_sync: Arc<AtomicBool>,
    read_only: bool,
    inline_entries_written: Arc<AtomicU64>,
    cold_entries_written: Arc<AtomicU64>,
}

impl std::fmt::Debug for MdbxStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MdbxStore")
            .field("path", &self.path)
            .field("read_only", &self.read_only)
            .field("tiering", &self.tiering)
            .field("opening_sync_profile", &self.opening_sync_profile)
            .field(
                "state_generation",
                &self.state_generation.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl MdbxStore {
    /// Opens or creates an [`MdbxStore`] using `config`.
    pub fn open(config: &MdbxConfig) -> StorageResult<Self> {
        let read_only = config.storage.read_only;
        if !read_only {
            fs::create_dir_all(&config.storage.path).map_err(|err| {
                StorageError::io(format!(
                    "failed to create MDBX directory {}: {err}",
                    config.storage.path.display()
                ))
            })?;
        }

        let max_size = isize::try_from(config.max_map_size).unwrap_or(isize::MAX);
        let mode = if read_only {
            Mode::ReadOnly
        } else {
            Mode::ReadWrite(ReadWriteOptions {
                sync_mode: sync_mode_for(config.sync_profile),
                min_size: None,
                max_size: Some(max_size),
                growth_step: Some(config.growth_step),
                shrink_threshold: Some(-1),
            })
        };

        let options = DatabaseOptions {
            max_tables: Some(4),
            max_readers: Some(config.max_readers),
            page_size: config.page_size.map(PageSize::Set),
            no_rdahead: true,
            no_meminit: true,
            mode,
            ..Default::default()
        };

        let db = Arc::new(
            Database::<NoWriteMap>::open_with_options(&config.storage.path, options).map_err(
                |err| {
                    StorageError::io(format!(
                        "failed to open MDBX environment at {}: {err}",
                        config.storage.path.display()
                    ))
                },
            )?,
        );

        let (data_dbi, meta_dbi, committed_head) = init_tables_and_head(&db, read_only)?;
        let _ = meta_dbi;
        let static_dir = config.storage.path.join("static");
        let static_files = Arc::new(StaticFileStore::open(
            &static_dir,
            committed_head,
            config.static_file,
            read_only,
        )?);

        Ok(Self {
            path: config.storage.path.clone(),
            db,
            data_dbi,
            static_files,
            tiering: config.tiering,
            opening_sync_profile: config.sync_profile,
            active_sync_profile: Arc::new(Mutex::new(config.sync_profile)),
            write_lock: Arc::new(Mutex::new(CommitScratch::default())),
            snapshot_handlers: SnapshotHandlers::default(),
            state_generation: Arc::new(AtomicU64::new(0)),
            dirty_since_sync: Arc::new(AtomicBool::new(false)),
            read_only,
            inline_entries_written: Arc::new(AtomicU64::new(0)),
            cold_entries_written: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Returns tiering write counts and cold segment byte usage.
    #[must_use]
    pub fn tier_stats(&self) -> MdbxTierStats {
        MdbxTierStats {
            inline_entries_written: self.inline_entries_written.load(Ordering::Relaxed),
            cold_entries_written: self.cold_entries_written.load(Ordering::Relaxed),
            static_file_bytes: self.static_files.disk_usage_bytes(),
        }
    }

    fn map_mdbx_err(context: &str, err: libmdbx::Error) -> StorageError {
        StorageError::backend(format!("MDBX {context} failed: {err}"))
    }

    fn begin_ro_txn_resilient(
        db: &Database<NoWriteMap>,
    ) -> libmdbx::Result<Transaction<'_, RO, NoWriteMap>> {
        let mut attempts = 0u32;
        loop {
            match db.begin_ro_txn() {
                Ok(txn) => return Ok(txn),
                Err(libmdbx::Error::ReadersFull) if attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn set_sync_profile_internal(&self, target: MdbxSyncProfile) -> StorageResult<()> {
        if self.read_only {
            return Ok(());
        }
        let _guard = self.write_lock.lock();
        let mut active = self.active_sync_profile.lock();
        if *active == target {
            return Ok(());
        }

        let clear_mask = (mdbx_sys::MDBX_UTTERLY_NOSYNC
            | mdbx_sys::MDBX_SAFE_NOSYNC
            | mdbx_sys::MDBX_NOMETASYNC) as mdbx_sys::MDBX_env_flags_t;
        let rc_clear = unsafe { mdbx_sys::mdbx_env_set_flags(self.db.ptr().0, clear_mask, false) };
        if rc_clear != 0 {
            return Err(StorageError::backend(format!(
                "mdbx_env_set_flags(clear) failed with rc={rc_clear}"
            )));
        }

        let set_flags = match target {
            MdbxSyncProfile::Durable => 0,
            MdbxSyncProfile::CatchUp | MdbxSyncProfile::FastSync => {
                mdbx_sys::MDBX_UTTERLY_NOSYNC as mdbx_sys::MDBX_env_flags_t
            }
        };
        if set_flags != 0 {
            let rc_set = unsafe { mdbx_sys::mdbx_env_set_flags(self.db.ptr().0, set_flags, true) };
            if rc_set != 0 {
                return Err(StorageError::backend(format!(
                    "mdbx_env_set_flags(set) failed with rc={rc_set}"
                )));
            }
        }

        if target == MdbxSyncProfile::Durable && self.dirty_since_sync.swap(false, Ordering::AcqRel)
        {
            self.static_files.sync()?;
            self.db
                .sync(true)
                .map_err(|err| Self::map_mdbx_err("sync", err))?;
        }
        *active = target;
        Ok(())
    }

    /// Commits a slice of `(key, Option<value>)` mutations **already sorted ascending by `key`**.
    pub(crate) fn apply_sorted_mutations(
        &self,
        mutations: &[(&[u8], Option<&[u8]>)],
        force_durable: bool,
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> StorageResult<()> {
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }
        if mutations.is_empty() {
            if force_durable {
                self.try_flush_durable()?;
            }
            return Ok(());
        }

        let mut scratch = self.write_lock.lock();
        self.apply_sorted_mutations_locked(&mut scratch, mutations, force_durable, profiler)
    }

    fn apply_sorted_mutations_locked(
        &self,
        scratch: &mut CommitScratch,
        mutations: &[(&[u8], Option<&[u8]>)],
        force_durable: bool,
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> StorageResult<()> {
        let active_profile = *self.active_sync_profile.lock();
        let durable_commit = force_durable || active_profile == MdbxSyncProfile::Durable;

        let prev_static_head = self.static_files.current_head();
        let (cold_refs, new_static_head, inline_count) = {
            let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::WriteBatchBuild);
            scratch.cold_indices.clear();
            let mut cold_payloads: Vec<&[u8]> = Vec::new();
            let mut inline_total = 0u64;

            for (idx, (key, value)) in mutations.iter().enumerate() {
                if let Some(val) = value {
                    if self.tiering.should_offload(key, val) {
                        scratch.cold_indices.push(idx);
                        cold_payloads.push(val);
                    } else {
                        inline_total += 1;
                    }
                }
            }

            if cold_payloads.is_empty() {
                (Vec::new(), None, inline_total)
            } else {
                let (refs, head) = self
                    .static_files
                    .append_batch(&cold_payloads, durable_commit)?;
                (refs, Some(head), inline_total)
            }
        };

        let db_write_result: StorageResult<()> = (|| {
            let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::DatabaseWrite);
            let txn = self
                .db
                .begin_rw_txn()
                .map_err(|err| Self::map_mdbx_err("begin_rw_txn", err))?;
            let txn_raw = txn.txn().0;

            let mut next_cold_pos = 0usize;
            for (idx, (key, value)) in mutations.iter().enumerate() {
                let is_cold = next_cold_pos < scratch.cold_indices.len()
                    && scratch.cold_indices[next_cold_pos] == idx;
                match value {
                    Some(_) if is_cold => {
                        let ptr = cold_refs[next_cold_pos];
                        next_cold_pos += 1;
                        let encoded_ptr = ptr.encode();
                        let mut buf = [0u8; 1 + StaticFileRef::ENCODED_SIZE];
                        buf[0] = TAG_STATIC_REF;
                        buf[1..].copy_from_slice(&encoded_ptr);
                        put_raw_with_dbi(txn_raw, self.data_dbi, key, &buf)?;
                    }
                    Some(val) => {
                        scratch.val_buf.clear();
                        scratch.val_buf.reserve(1 + val.len());
                        scratch.val_buf.push(TAG_INLINE);
                        scratch.val_buf.extend_from_slice(val);
                        put_raw_with_dbi(txn_raw, self.data_dbi, key, &scratch.val_buf)?;
                    }
                    None => {
                        del_raw_with_dbi(txn_raw, self.data_dbi, key)?;
                    }
                }
            }

            if let Some(head) = new_static_head {
                let meta_tbl = txn
                    .open_table(META_TABLE_NAME)
                    .map_err(|err| Self::map_mdbx_err("open meta table", err))?;
                txn.put(
                    &meta_tbl,
                    META_KEY_STATIC_HEAD,
                    head.encode(),
                    WriteFlags::UPSERT,
                )
                .map_err(|err| Self::map_mdbx_err("put static_head", err))?;
            }

            txn.commit()
                .map_err(|err| StorageError::commit_failed(format!("MDBX commit failed: {err}")))?;
            Ok(())
        })();
        if let Err(err) = db_write_result {
            if new_static_head.is_some() {
                let _ = self
                    .static_files
                    .rollback_uncommitted_tail(prev_static_head);
            }
            return Err(err);
        }

        // Only run post-commit sync AFTER the rollback guard so a failed sync never truncates
        // cold data whose StaticFileRef pointers were already committed in MDBX.
        if durable_commit && active_profile != MdbxSyncProfile::Durable {
            self.db
                .sync(true)
                .map_err(|err| Self::map_mdbx_err("sync durable override", err))?;
        }
        if durable_commit || active_profile == MdbxSyncProfile::Durable {
            self.dirty_since_sync.store(false, Ordering::Release);
        } else {
            self.dirty_since_sync.store(true, Ordering::Release);
        }

        let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::CacheInvalidation);
        self.state_generation.fetch_add(1, Ordering::AcqRel);
        if !scratch.cold_indices.is_empty() {
            self.cold_entries_written
                .fetch_add(scratch.cold_indices.len() as u64, Ordering::Relaxed);
        }
        if inline_count > 0 {
            self.inline_entries_written
                .fetch_add(inline_count, Ordering::Relaxed);
        }

        Ok(())
    }

    fn commit_tracked_and_raw_entries_impl(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> StorageResult<()> {
        if entries.is_empty() && raw_puts.is_empty() {
            return Ok(());
        }
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }

        let mut scratch = self.write_lock.lock();
        let CommitScratch {
            key_arena,
            val_buf,
            cold_indices,
            spans,
        } = &mut *scratch;
        key_arena.clear();
        spans.clear();
        spans.reserve(entries.len() + raw_puts.len());

        for (key, value) in entries.iter() {
            let offset = key_arena.len();
            key_arena.extend_from_slice(&key.id().to_le_bytes());
            key_arena.extend_from_slice(key.key());
            let len = key_arena.len() - offset;
            spans.push(TrackedSpan {
                raw_put_idx: 0,
                offset,
                len,
                is_raw_put: false,
                value_len: value.map_or(0, <[u8]>::len),
                value_ptr: value.map(<[u8]>::as_ptr),
            });
        }

        for (idx, (_, value)) in raw_puts.iter().enumerate() {
            spans.push(TrackedSpan {
                raw_put_idx: idx,
                offset: 0,
                len: 0,
                is_raw_put: true,
                value_len: value.len(),
                value_ptr: Some(value.as_ptr()),
            });
        }

        let span_key = |span: &TrackedSpan| -> &[u8] {
            if span.is_raw_put {
                raw_puts[span.raw_put_idx].0.as_slice()
            } else {
                &key_arena[span.offset..span.offset + span.len]
            }
        };

        spans.sort_by(|lhs, rhs| span_key(lhs).cmp(span_key(rhs)));

        let mut mutations: Vec<(&[u8], Option<&[u8]>)> = Vec::with_capacity(spans.len());
        for span in spans.iter() {
            let key_slice = span_key(span);
            let val_opt = span.value_ptr.map(|ptr| {
                // SAFETY: Every pointer originates from `&[u8]` inside `entries` or `raw_puts`
                // alive for the entire duration of this function.
                unsafe { std::slice::from_raw_parts(ptr, span.value_len) }
            });
            if let Some((last_key, last_val)) = mutations.last_mut()
                && *last_key == key_slice
            {
                *last_val = val_opt;
            } else {
                mutations.push((key_slice, val_opt));
            }
        }

        // Release `spans` pointers before `apply_sorted_mutations_locked` mutates `val_buf`/`cold_indices`.
        let active_profile = *self.active_sync_profile.lock();
        let durable_commit = active_profile == MdbxSyncProfile::Durable;

        let prev_static_head = self.static_files.current_head();
        let (cold_refs, new_static_head, inline_count) = {
            let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::WriteBatchBuild);
            cold_indices.clear();
            let mut cold_payloads: Vec<&[u8]> = Vec::new();
            let mut inline_total = 0u64;

            for (idx, (key, value)) in mutations.iter().enumerate() {
                if let Some(val) = value {
                    if self.tiering.should_offload(key, val) {
                        cold_indices.push(idx);
                        cold_payloads.push(val);
                    } else {
                        inline_total += 1;
                    }
                }
            }

            if cold_payloads.is_empty() {
                (Vec::new(), None, inline_total)
            } else {
                let (refs, head) = self
                    .static_files
                    .append_batch(&cold_payloads, durable_commit)?;
                (refs, Some(head), inline_total)
            }
        };

        let db_write_result: StorageResult<()> = (|| {
            let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::DatabaseWrite);
            let txn = self
                .db
                .begin_rw_txn()
                .map_err(|err| Self::map_mdbx_err("begin_rw_txn", err))?;
            let txn_raw = txn.txn().0;

            let mut next_cold_pos = 0usize;
            for (idx, (key, value)) in mutations.iter().enumerate() {
                let is_cold =
                    next_cold_pos < cold_indices.len() && cold_indices[next_cold_pos] == idx;
                match value {
                    Some(_) if is_cold => {
                        let ptr = cold_refs[next_cold_pos];
                        next_cold_pos += 1;
                        let encoded_ptr = ptr.encode();
                        let mut buf = [0u8; 1 + StaticFileRef::ENCODED_SIZE];
                        buf[0] = TAG_STATIC_REF;
                        buf[1..].copy_from_slice(&encoded_ptr);
                        put_raw_with_dbi(txn_raw, self.data_dbi, key, &buf)?;
                    }
                    Some(val) => {
                        val_buf.clear();
                        val_buf.reserve(1 + val.len());
                        val_buf.push(TAG_INLINE);
                        val_buf.extend_from_slice(val);
                        put_raw_with_dbi(txn_raw, self.data_dbi, key, val_buf)?;
                    }
                    None => {
                        del_raw_with_dbi(txn_raw, self.data_dbi, key)?;
                    }
                }
            }

            if let Some(head) = new_static_head {
                let meta_tbl = txn
                    .open_table(META_TABLE_NAME)
                    .map_err(|err| Self::map_mdbx_err("open meta table", err))?;
                txn.put(
                    &meta_tbl,
                    META_KEY_STATIC_HEAD,
                    head.encode(),
                    WriteFlags::UPSERT,
                )
                .map_err(|err| Self::map_mdbx_err("put static_head", err))?;
            }

            txn.commit()
                .map_err(|err| StorageError::commit_failed(format!("MDBX commit failed: {err}")))?;

            if !durable_commit {
                self.dirty_since_sync.store(true, Ordering::Release);
            }
            Ok(())
        })();
        if let Err(err) = db_write_result {
            if new_static_head.is_some() {
                let _ = self
                    .static_files
                    .rollback_uncommitted_tail(prev_static_head);
            }
            return Err(err);
        }

        let _stage = StoreCommitTimer::new(profiler, StoreCommitStage::CacheInvalidation);
        self.state_generation.fetch_add(1, Ordering::AcqRel);
        if !cold_indices.is_empty() {
            self.cold_entries_written
                .fetch_add(cold_indices.len() as u64, Ordering::Relaxed);
        }
        if inline_count > 0 {
            self.inline_entries_written
                .fetch_add(inline_count, Ordering::Relaxed);
        }
        spans.clear();

        Ok(())
    }
}

impl WriteStore<Vec<u8>, Vec<u8>> for MdbxStore {
    fn delete(&mut self, key: Vec<u8>) -> StorageResult<()> {
        let mutation = [(key.as_slice(), None)];
        self.apply_sorted_mutations(&mutation, false, None)
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        let mutation = [(key.as_slice(), Some(value.as_slice()))];
        self.apply_sorted_mutations(&mutation, false, None)
    }

    fn put_sync(&mut self, key: Vec<u8>, value: Vec<u8>) -> StorageResult<()> {
        let mutation = [(key.as_slice(), Some(value.as_slice()))];
        self.apply_sorted_mutations(&mutation, true, None)
    }
}

impl ReadOnlyStoreGeneric<Vec<u8>, Vec<u8>> for MdbxStore {
    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        get_raw_with_dbi(txn.txn().0, self.data_dbi, key, &self.static_files)
    }

    fn try_multi_get(&self, keys: &[Vec<u8>]) -> Vec<Option<Vec<u8>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        let txn_raw = txn.txn().0;
        keys.iter()
            .map(|key| get_raw_with_dbi(txn_raw, self.data_dbi, key, &self.static_files))
            .collect()
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        Box::new(MdbxRangeIter::new(
            Arc::clone(&self.db),
            Arc::clone(&self.static_files),
            key_prefix.map(Vec::as_slice),
            None,
            direction,
        ))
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
        Box::new(MdbxRangeIter::new(
            Arc::clone(&self.db),
            Arc::clone(&self.static_files),
            (!lower.is_empty()).then_some(lower.as_slice()),
            upper.as_deref(),
            SeekDirection::Backward,
        ))
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for MdbxStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        let txn_raw = txn.txn().0;
        key.with_serialized_bytes(|raw| {
            get_raw_with_dbi(txn_raw, self.data_dbi, raw, &self.static_files)
                .map(StorageItem::from_bytes)
        })
    }

    fn try_multi_get(&self, keys: &[StorageKey]) -> Vec<Option<StorageItem>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        let txn_raw = txn.txn().0;
        keys.iter()
            .map(|key| {
                key.with_serialized_bytes(|raw| {
                    get_raw_with_dbi(txn_raw, self.data_dbi, raw, &self.static_files)
                        .map(StorageItem::from_bytes)
                })
            })
            .collect()
    }

    fn contains(&self, key: &StorageKey) -> bool {
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        let txn_raw = txn.txn().0;
        key.with_serialized_bytes(|raw| contains_raw_with_dbi(txn_raw, self.data_dbi, raw))
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(StorageKey::to_array);
        let iter = MdbxRangeIter::new(
            Arc::clone(&self.db),
            Arc::clone(&self.static_files),
            prefix_bytes.as_deref(),
            None,
            direction,
        );
        Box::new(iter.map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v))))
    }

    fn find_backward_from(
        &self,
        key_prefix: Option<&StorageKey>,
        upper_bound_prefix: &StorageKey,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(StorageKey::to_array);
        let upper_bytes = upper_bound_prefix.to_array();
        let Some((lower, upper)) =
            bounded_reverse_interval(prefix_bytes.as_deref(), upper_bytes.as_slice())
        else {
            return Box::new(std::iter::empty());
        };
        let iter = MdbxRangeIter::new(
            Arc::clone(&self.db),
            Arc::clone(&self.static_files),
            (!lower.is_empty()).then_some(lower.as_slice()),
            upper.as_deref(),
            SeekDirection::Backward,
        );
        Box::new(iter.map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v))))
    }
}

impl ReadOnlyStore for MdbxStore {
    fn seek_limited(
        &self,
        key_prefix: Option<&StorageKey>,
        start: Option<&StorageKey>,
        direction: SeekDirection,
        limit: usize,
    ) -> Vec<(StorageKey, StorageItem)> {
        let prefix_bytes = key_prefix.map(StorageKey::to_array);
        let start_bytes = start.map(StorageKey::to_array);
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        seek_limited_from_ro_txn(
            &txn,
            &self.static_files,
            prefix_bytes.as_deref(),
            start_bytes.as_deref(),
            direction,
            limit,
        )
        .into_iter()
        .map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v)))
        .collect()
    }
}

impl Store for MdbxStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        let tx = Self::begin_ro_txn_resilient(&self.db)
            .expect("failed to begin MDBX read-only transaction for snapshot");
        let store_arc = Arc::new(self.clone_shared_handle());
        let snapshot = Arc::new(MdbxSnapshot::new(
            Arc::clone(&self.db),
            self.data_dbi,
            store_arc,
            Arc::clone(&self.static_files),
            tx,
        ));
        let trait_snapshot: Arc<dyn StoreSnapshot> = snapshot;
        self.snapshot_handlers
            .trigger(self, Arc::clone(&trait_snapshot));
        trait_snapshot
    }

    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
        self.snapshot_handlers.register(handler);
    }

    fn enable_fast_sync_mode(&self) {
        let _ = self.set_sync_profile_internal(MdbxSyncProfile::FastSync);
    }

    fn disable_fast_sync_mode(&self) {
        let _ = self.set_sync_profile_internal(MdbxSyncProfile::Durable);
    }

    fn enable_catch_up_mode(&self) {
        let _ = self.set_sync_profile_internal(MdbxSyncProfile::CatchUp);
    }

    fn disable_catch_up_mode(&self) {
        let _ = self.set_sync_profile_internal(self.opening_sync_profile);
    }

    fn flush(&self) {
        let _ = self.try_flush_durable();
    }

    fn try_flush_durable(&self) -> StorageResult<()> {
        if self.read_only {
            return Ok(());
        }
        let _guard = self.write_lock.lock();
        self.static_files.sync()?;
        self.db
            .sync(true)
            .map_err(|err| Self::map_mdbx_err("sync", err))?;
        self.dirty_since_sync.store(false, Ordering::Release);
        Ok(())
    }

    fn supports_durable_writes(&self) -> bool {
        true
    }

    fn checkpoint(&self, target: &Path) -> StorageResult<()> {
        if target.exists() {
            return Err(StorageError::invalid_operation(format!(
                "checkpoint path {} already exists",
                target.display()
            )));
        }
        let _guard = self.write_lock.lock();

        fs::create_dir_all(target).map_err(|err| {
            StorageError::io(format!(
                "failed to create checkpoint directory {}: {err}",
                target.display()
            ))
        })?;

        let committed_head = {
            let txn = self
                .db
                .begin_ro_txn()
                .map_err(|err| Self::map_mdbx_err("checkpoint begin_ro_txn", err))?;
            read_static_head(&txn)?
        };

        let mdbx_dest = target.join("mdbx.dat");
        copy_mdbx_env(self.db.ptr().0, &mdbx_dest)?;
        self.static_files
            .checkpoint(&target.join("static"), committed_head)?;
        Ok(())
    }

    fn key_space_sizes(&self, prefix_len: usize) -> StorageResult<StoreKeySpaceReport> {
        let txn = self
            .db
            .begin_ro_txn()
            .map_err(|err| Self::map_mdbx_err("key_space_sizes begin_ro_txn", err))?;
        let data_tbl = txn
            .open_table(DATA_TABLE_NAME)
            .map_err(|err| Self::map_mdbx_err("key_space_sizes open data", err))?;
        let mut cursor = txn
            .cursor(&data_tbl)
            .map_err(|err| Self::map_mdbx_err("key_space_sizes cursor", err))?;

        let mut report = StoreKeySpaceReport::default();
        let mut current: Option<StoreKeySpace> = None;

        for row in cursor.iter_start::<Cow<'_, [u8]>, Cow<'_, [u8]>>() {
            let (key, tagged) =
                row.map_err(|err| Self::map_mdbx_err("key_space_sizes iter", err))?;
            let val_len = logical_value_len(&tagged)?;
            let entry_bytes = (key.len() as u64).saturating_add(val_len);
            report.entries = report.entries.saturating_add(1);
            report.bytes = report.bytes.saturating_add(entry_bytes);

            let group_prefix = if prefix_len == 0 || key.len() <= prefix_len {
                key.as_ref()
            } else {
                &key[..prefix_len]
            };

            match current.as_mut() {
                Some(group) if group.prefix.as_slice() == group_prefix => {
                    group.entries = group.entries.saturating_add(1);
                    group.bytes = group.bytes.saturating_add(entry_bytes);
                }
                _ => {
                    if let Some(finished) = current.take() {
                        report.groups.push(finished);
                    }
                    current = Some(StoreKeySpace {
                        prefix: group_prefix.to_vec(),
                        entries: 1,
                        bytes: entry_bytes,
                    });
                }
            }
        }
        if let Some(finished) = current {
            report.groups.push(finished);
        }

        report.groups.sort_by(|lhs, rhs| {
            rhs.bytes
                .cmp(&lhs.bytes)
                .then_with(|| lhs.prefix.cmp(&rhs.prefix))
        });

        Ok(report)
    }

    fn state_generation(&self) -> u64 {
        self.state_generation.load(Ordering::Acquire)
    }

    fn commit_tracked_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        Some(self.commit_tracked_and_raw_entries_impl(entries, &[], profiler))
    }

    fn commit_tracked_and_raw_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        Some(self.commit_tracked_and_raw_entries_impl(entries, raw_puts, profiler))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl MdbxStore {
    fn clone_shared_handle(&self) -> Self {
        Self {
            path: self.path.clone(),
            db: Arc::clone(&self.db),
            data_dbi: self.data_dbi,
            static_files: Arc::clone(&self.static_files),
            tiering: self.tiering,
            opening_sync_profile: self.opening_sync_profile,
            active_sync_profile: Arc::clone(&self.active_sync_profile),
            write_lock: Arc::clone(&self.write_lock),
            snapshot_handlers: SnapshotHandlers::default(),
            state_generation: Arc::clone(&self.state_generation),
            dirty_since_sync: Arc::clone(&self.dirty_since_sync),
            read_only: self.read_only,
            inline_entries_written: Arc::clone(&self.inline_entries_written),
            cold_entries_written: Arc::clone(&self.cold_entries_written),
        }
    }
}

fn sync_mode_for(profile: MdbxSyncProfile) -> SyncMode {
    match profile {
        MdbxSyncProfile::Durable => SyncMode::Durable,
        MdbxSyncProfile::CatchUp | MdbxSyncProfile::FastSync => SyncMode::UtterlyNoSync,
    }
}

fn init_tables_and_head(
    db: &Database<NoWriteMap>,
    read_only: bool,
) -> StorageResult<(mdbx_sys::MDBX_dbi, mdbx_sys::MDBX_dbi, StaticFileHead)> {
    if read_only {
        let txn = db
            .begin_ro_txn()
            .map_err(|err| MdbxStore::map_mdbx_err("init begin_ro_txn", err))?;
        let data_tbl = txn
            .open_table(DATA_TABLE_NAME)
            .map_err(|err| MdbxStore::map_mdbx_err("init open data table", err))?;
        let meta_tbl = txn
            .open_table(META_TABLE_NAME)
            .map_err(|err| MdbxStore::map_mdbx_err("init open meta table", err))?;
        let data_dbi = data_tbl.dbi();
        let meta_dbi = meta_tbl.dbi();
        let head = read_static_head(&txn)?;
        return Ok((data_dbi, meta_dbi, head));
    }

    let txn = db
        .begin_rw_txn()
        .map_err(|err| MdbxStore::map_mdbx_err("init begin_rw_txn", err))?;
    let data_tbl = txn
        .create_table(DATA_TABLE_NAME, TableFlags::empty())
        .map_err(|err| MdbxStore::map_mdbx_err("init create data table", err))?;
    let meta_tbl = txn
        .create_table(META_TABLE_NAME, TableFlags::empty())
        .map_err(|err| MdbxStore::map_mdbx_err("init create meta table", err))?;

    if txn
        .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_VERSION)
        .map_err(|err| MdbxStore::map_mdbx_err("init get version", err))?
        .is_none()
    {
        txn.put(
            &meta_tbl,
            META_KEY_VERSION,
            SCHEMA_VERSION.to_le_bytes(),
            WriteFlags::UPSERT,
        )
        .map_err(|err| MdbxStore::map_mdbx_err("init put version", err))?;
    }

    let head = match txn
        .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_STATIC_HEAD)
        .map_err(|err| MdbxStore::map_mdbx_err("init get static_head", err))?
    {
        Some(bytes) => StaticFileHead::decode(&bytes).ok_or_else(|| {
            StorageError::serialization("corrupt static_head metadata entry in MDBX")
        })?,
        None => {
            let head = StaticFileHead::default();
            txn.put(
                &meta_tbl,
                META_KEY_STATIC_HEAD,
                head.encode(),
                WriteFlags::UPSERT,
            )
            .map_err(|err| MdbxStore::map_mdbx_err("init put static_head", err))?;
            head
        }
    };

    txn.prime_for_permaopen(data_tbl);
    txn.prime_for_permaopen(meta_tbl);
    let (_, tables) = txn
        .commit_and_rebind_open_dbs()
        .map_err(|err| MdbxStore::map_mdbx_err("init commit", err))?;
    Ok((tables[0].dbi(), tables[1].dbi(), head))
}

fn read_static_head<K: libmdbx::TransactionKind>(
    txn: &Transaction<'_, K, NoWriteMap>,
) -> StorageResult<StaticFileHead> {
    let meta_tbl = match txn.open_table(META_TABLE_NAME) {
        Ok(tbl) => tbl,
        Err(libmdbx::Error::NotFound) => return Ok(StaticFileHead::default()),
        Err(err) => return Err(MdbxStore::map_mdbx_err("open meta table", err)),
    };
    let Some(bytes) = txn
        .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_STATIC_HEAD)
        .map_err(|err| MdbxStore::map_mdbx_err("read static_head", err))?
    else {
        return Ok(StaticFileHead::default());
    };
    StaticFileHead::decode(&bytes)
        .ok_or_else(|| StorageError::serialization("corrupt static_head metadata entry in MDBX"))
}

fn copy_mdbx_env(env: *mut mdbx_sys::MDBX_env, dest_file: &Path) -> StorageResult<()> {
    let flags = mdbx_sys::MDBX_CP_COMPACT as mdbx_sys::MDBX_copy_flags_t;
    #[cfg(windows)]
    let rc: c_int = {
        use std::os::windows::ffi::OsStrExt;
        let mut wide: Vec<u16> = dest_file.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(StorageError::invalid_operation(
                "checkpoint path contains NUL byte",
            ));
        }
        wide.push(0);
        unsafe { mdbx_sys::mdbx_env_copyW(env, wide.as_ptr(), flags) }
    };
    #[cfg(unix)]
    let rc: c_int = {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let c_path = CString::new(dest_file.as_os_str().as_bytes())
            .map_err(|_| StorageError::invalid_operation("checkpoint path contains NUL byte"))?;
        unsafe { mdbx_sys::mdbx_env_copy(env, c_path.as_ptr(), flags) }
    };
    if rc != 0 {
        return Err(StorageError::io(format!(
            "mdbx_env_copy to {} failed with rc={rc}",
            dest_file.display()
        )));
    }
    Ok(())
}

#[inline]
fn put_raw_with_dbi(
    txn: *mut mdbx_sys::MDBX_txn,
    dbi: mdbx_sys::MDBX_dbi,
    key: &[u8],
    value: &[u8],
) -> StorageResult<()> {
    let key_val = mdbx_sys::MDBX_val {
        iov_len: key.len(),
        iov_base: key.as_ptr() as *mut c_void,
    };
    let mut data_val = mdbx_sys::MDBX_val {
        iov_len: value.len(),
        iov_base: value.as_ptr() as *mut c_void,
    };
    let rc = unsafe {
        mdbx_sys::mdbx_put(
            txn,
            dbi,
            &key_val,
            &mut data_val,
            mdbx_sys::MDBX_UPSERT as mdbx_sys::MDBX_put_flags_t,
        )
    };
    if rc != mdbx_sys::MDBX_SUCCESS {
        return Err(StorageError::backend(format!(
            "MDBX mdbx_put failed with rc={rc}"
        )));
    }
    Ok(())
}

#[inline]
fn del_raw_with_dbi(
    txn: *mut mdbx_sys::MDBX_txn,
    dbi: mdbx_sys::MDBX_dbi,
    key: &[u8],
) -> StorageResult<()> {
    let key_val = mdbx_sys::MDBX_val {
        iov_len: key.len(),
        iov_base: key.as_ptr() as *mut c_void,
    };
    let rc = unsafe { mdbx_sys::mdbx_del(txn, dbi, &key_val, std::ptr::null()) };
    if rc != mdbx_sys::MDBX_SUCCESS && rc != mdbx_sys::MDBX_NOTFOUND {
        return Err(StorageError::backend(format!(
            "MDBX mdbx_del failed with rc={rc}"
        )));
    }
    Ok(())
}

/// Direct point lookup via cached `MDBX_dbi` bypassing `open_table` / `CString`.
#[inline]
pub(crate) fn get_raw_with_dbi(
    txn: *mut mdbx_sys::MDBX_txn,
    dbi: mdbx_sys::MDBX_dbi,
    key: &[u8],
    static_files: &StaticFileStore,
) -> Option<Vec<u8>> {
    let key_val = mdbx_sys::MDBX_val {
        iov_len: key.len(),
        iov_base: key.as_ptr() as *mut c_void,
    };
    let mut data_val = mdbx_sys::MDBX_val {
        iov_len: 0,
        iov_base: std::ptr::null_mut(),
    };
    let rc = unsafe { mdbx_sys::mdbx_get(txn, dbi, &key_val, &mut data_val) };
    match rc {
        mdbx_sys::MDBX_SUCCESS => {
            // SAFETY: In a read-only transaction `data_val` points to immutable mmap pages
            // valid for the lifetime of `txn` (which is still alive on this stack).
            let slice = unsafe {
                if data_val.iov_len == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(data_val.iov_base as *const u8, data_val.iov_len)
                }
            };
            Some(decode_tagged_value(slice, static_files).expect("decode MDBX value"))
        }
        mdbx_sys::MDBX_NOTFOUND => None,
        other => panic!("MDBX mdbx_get failed with rc={other}"),
    }
}

#[inline]
fn contains_raw_with_dbi(
    txn: *mut mdbx_sys::MDBX_txn,
    dbi: mdbx_sys::MDBX_dbi,
    key: &[u8],
) -> bool {
    let key_val = mdbx_sys::MDBX_val {
        iov_len: key.len(),
        iov_base: key.as_ptr() as *mut c_void,
    };
    let mut data_val = mdbx_sys::MDBX_val {
        iov_len: 0,
        iov_base: std::ptr::null_mut(),
    };
    let rc = unsafe { mdbx_sys::mdbx_get(txn, dbi, &key_val, &mut data_val) };
    match rc {
        mdbx_sys::MDBX_SUCCESS => true,
        mdbx_sys::MDBX_NOTFOUND => false,
        other => panic!("MDBX mdbx_get(contains) failed with rc={other}"),
    }
}

pub(crate) fn seek_limited_from_ro_txn(
    txn: &Transaction<'_, RO, NoWriteMap>,
    static_files: &StaticFileStore,
    key_prefix: Option<&[u8]>,
    start: Option<&[u8]>,
    direction: SeekDirection,
    limit: usize,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    if limit == 0 {
        return Vec::new();
    }

    let data_tbl = txn.open_table(DATA_TABLE_NAME).expect("open data table");
    let mut cursor = txn.cursor(&data_tbl).expect("open MDBX cursor");
    let mut out = Vec::with_capacity(limit.min(64));

    match direction {
        SeekDirection::Forward => {
            if let (Some(prefix), Some(cursor_key)) = (key_prefix, start)
                && prefix_successor(prefix).is_some_and(|upper| cursor_key >= upper.as_slice())
            {
                return Vec::new();
            }
            let seek_key = match (key_prefix, start) {
                (Some(p), Some(s)) if s > p => s,
                (Some(p), _) => p,
                (None, Some(s)) => s,
                (None, None) => &[],
            };
            let mut item = if seek_key.is_empty() {
                cursor.first::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
            } else {
                cursor.set_range::<Cow<'_, [u8]>, Cow<'_, [u8]>>(seek_key)
            }
            .expect("MDBX seek");

            while let Some((key, tagged)) = item {
                if let Some(prefix) = key_prefix
                    && !key.starts_with(prefix)
                {
                    break;
                }
                if let Some(cursor_key) = start
                    && key.as_ref() <= cursor_key
                {
                    item = cursor
                        .next::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                        .expect("MDBX next");
                    continue;
                }
                let value = decode_tagged_value(&tagged, static_files).expect("decode value");
                out.push((key.into_owned(), value));
                if out.len() == limit {
                    break;
                }
                item = cursor
                    .next::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                    .expect("MDBX next");
            }
        }
        SeekDirection::Backward => {
            if let (Some(prefix), Some(cursor_key)) = (key_prefix, start)
                && cursor_key <= prefix
            {
                return Vec::new();
            }
            let prefix_upper =
                key_prefix.and_then(|p| (!p.is_empty()).then(|| prefix_successor(p)).flatten());
            let effective_upper: Option<&[u8]> = match (prefix_upper.as_deref(), start) {
                (Some(u), Some(s)) => Some(u.min(s)),
                (Some(u), None) => Some(u),
                (None, Some(s)) => Some(s),
                (None, None) => None,
            };

            let mut item = match effective_upper {
                Some(upper) => {
                    if cursor
                        .set_range::<Cow<'_, [u8]>, Cow<'_, [u8]>>(upper)
                        .expect("MDBX set_range")
                        .is_some()
                    {
                        cursor
                            .prev::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                            .expect("MDBX prev")
                    } else {
                        cursor
                            .last::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                            .expect("MDBX last")
                    }
                }
                None => cursor
                    .last::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                    .expect("MDBX last"),
            };

            while let Some((key, tagged)) = item {
                if let Some(prefix) = key_prefix
                    && !key.starts_with(prefix)
                {
                    break;
                }
                if let Some(cursor_key) = start
                    && key.as_ref() >= cursor_key
                {
                    item = cursor
                        .prev::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                        .expect("MDBX prev");
                    continue;
                }
                let value = decode_tagged_value(&tagged, static_files).expect("decode value");
                out.push((key.into_owned(), value));
                if out.len() == limit {
                    break;
                }
                item = cursor
                    .prev::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                    .expect("MDBX prev");
            }
        }
    }

    out
}

/// Fetches up to `chunk_limit` `(key, decoded_value)` pairs from a read-only transaction,
/// returning `(rows, exhausted)`.
pub(crate) fn fetch_range_chunk(
    tx: &Transaction<'_, RO, NoWriteMap>,
    static_files: &StaticFileStore,
    prefix: Option<&[u8]>,
    upper_exclusive: Option<&[u8]>,
    direction: SeekDirection,
    last_yielded_key: Option<&[u8]>,
    chunk_limit: usize,
) -> (Vec<(Vec<u8>, Vec<u8>)>, bool) {
    let data_tbl = tx.open_table(DATA_TABLE_NAME).expect("open data table");
    let mut cursor = tx.cursor(&data_tbl).expect("open cursor");

    let mut rows = Vec::with_capacity(chunk_limit);
    let mut exhausted = false;

    match direction {
        SeekDirection::Forward => {
            let mut item = match last_yielded_key {
                Some(last) => cursor
                    .set_range::<Cow<'_, [u8]>, Cow<'_, [u8]>>(last)
                    .expect("set_range"),
                None => match prefix.filter(|p| !p.is_empty()) {
                    Some(p) => cursor
                        .set_range::<Cow<'_, [u8]>, Cow<'_, [u8]>>(p)
                        .expect("set_range"),
                    None => cursor
                        .first::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                        .expect("first"),
                },
            };

            while let Some((k, tagged)) = item {
                if let Some(last) = last_yielded_key
                    && k.as_ref() <= last
                {
                    item = cursor.next::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("next");
                    continue;
                }
                if let Some(p) = prefix.filter(|p| !p.is_empty())
                    && !k.starts_with(p)
                {
                    exhausted = true;
                    break;
                }
                if let Some(u) = upper_exclusive
                    && k.as_ref() >= u
                {
                    exhausted = true;
                    break;
                }
                let v = decode_tagged_value(&tagged, static_files).expect("decode");
                rows.push((k.into_owned(), v));
                if rows.len() == chunk_limit {
                    break;
                }
                item = cursor.next::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("next");
            }
            if rows.len() < chunk_limit {
                exhausted = true;
            }
        }
        SeekDirection::Backward => {
            let mut item = match last_yielded_key {
                Some(last) => {
                    if cursor
                        .set_range::<Cow<'_, [u8]>, Cow<'_, [u8]>>(last)
                        .expect("set_range")
                        .is_some()
                    {
                        cursor.prev::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("prev")
                    } else {
                        cursor.last::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("last")
                    }
                }
                None => {
                    let prefix_upper = prefix.filter(|p| !p.is_empty()).and_then(prefix_successor);
                    let effective_upper: Option<&[u8]> =
                        match (prefix_upper.as_deref(), upper_exclusive) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (Some(a), None) => Some(a),
                            (None, Some(b)) => Some(b),
                            (None, None) => None,
                        };
                    match effective_upper {
                        Some(upper) => {
                            if cursor
                                .set_range::<Cow<'_, [u8]>, Cow<'_, [u8]>>(upper)
                                .expect("set_range")
                                .is_some()
                            {
                                cursor.prev::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("prev")
                            } else {
                                cursor.last::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("last")
                            }
                        }
                        None => cursor.last::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("last"),
                    }
                }
            };

            while let Some((k, tagged)) = item {
                if let Some(last) = last_yielded_key
                    && k.as_ref() >= last
                {
                    item = cursor.prev::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("prev");
                    continue;
                }
                if let Some(u) = upper_exclusive
                    && k.as_ref() >= u
                {
                    item = cursor.prev::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("prev");
                    continue;
                }
                if let Some(p) = prefix.filter(|p| !p.is_empty())
                    && !k.starts_with(p)
                {
                    exhausted = true;
                    break;
                }
                let v = decode_tagged_value(&tagged, static_files).expect("decode");
                rows.push((k.into_owned(), v));
                if rows.len() == chunk_limit {
                    break;
                }
                item = cursor.prev::<Cow<'_, [u8]>, Cow<'_, [u8]>>().expect("prev");
            }
            if rows.len() < chunk_limit {
                exhausted = true;
            }
        }
    }

    (rows, exhausted)
}

/// Lazy chunked cursor iterator over short-lived `MDBX` read-only transactions.
///
/// Opens an `RO` transaction only per chunk refill and drops it immediately so
/// unexhausted iterators never pin `max_readers` slots or MVCC pages.
pub(crate) struct MdbxRangeIter {
    db: Arc<Database<NoWriteMap>>,
    static_files: Arc<StaticFileStore>,
    prefix: Option<Vec<u8>>,
    upper_exclusive: Option<Vec<u8>>,
    direction: SeekDirection,
    buffer: std::vec::IntoIter<(Vec<u8>, Vec<u8>)>,
    last_yielded_key: Option<Vec<u8>>,
    exhausted: bool,
    initial_pull: bool,
}

impl MdbxRangeIter {
    pub(crate) fn new(
        db: Arc<Database<NoWriteMap>>,
        static_files: Arc<StaticFileStore>,
        prefix: Option<&[u8]>,
        upper_exclusive: Option<&[u8]>,
        direction: SeekDirection,
    ) -> Self {
        Self {
            db,
            static_files,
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
        let txn = MdbxStore::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        let (rows, exhausted) = fetch_range_chunk(
            &txn,
            &self.static_files,
            self.prefix.as_deref(),
            self.upper_exclusive.as_deref(),
            self.direction,
            self.last_yielded_key.as_deref(),
            chunk_limit,
        );
        self.exhausted = exhausted;
        if let Some((last_key, _)) = rows.last() {
            self.last_yielded_key = Some(last_key.clone());
        }
        self.buffer = rows.into_iter();
    }
}

impl Iterator for MdbxRangeIter {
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
