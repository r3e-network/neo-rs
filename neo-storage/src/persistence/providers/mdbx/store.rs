//! Hybrid `MDBX` + [`StaticFileStore`] `Store` implementation.

#![allow(unsafe_code)]
// `bindgen` emits C enum constants as `i32` on MSVC and `u32` on Unix, so
// explicit casts to `MDBX_*_flags_t` are required cross-platform.
#![allow(trivial_numeric_casts)]

use super::codec::{
    ALL_DATA_TABLES, AlignedU32Key, DataTable, LEDGER_HASH_IDX_TABLE_NAME, LEDGER_TABLE_NAME,
    META_KEY_STATIC_HEAD, META_KEY_TIERING, META_KEY_VERSION, META_TABLE_NAME, MPT_TABLE_NAME,
    MdbxTables, OTHER_TABLE_NAME, SCHEMA_VERSION, STATE_TABLE_NAME, TAG_INLINE, TAG_STATIC_REF,
    TIERING_TAG_COLD_LEDGER_ONLY, TIERING_TAG_HYBRID, TIERING_TAG_INLINE_ONLY,
    bounded_reverse_interval, classify_data_key, decode_tagged_value, encode_physical_key,
    hash_idx_lower_inclusive, hash_idx_upper_exclusive, logical_value_len, prefix_successor,
    tables_for_prefix, with_decoded_tagged_value, with_logical_key,
};
use super::config::{MdbxConfig, MdbxSyncProfile, TieringPolicy};
use super::snapshot::MdbxSnapshot;
use crate::error::{StorageError, StorageResult};
use crate::persistence::{
    commit_profile::{StoreCommitProfiler, StoreCommitStage, StoreCommitTimer},
    providers::static_file::{StaticFileHead, StaticFileRef, StaticFileStore},
    read_only_store::{ReadOnlyStore, ReadOnlyStoreGeneric},
    store::{
        ConsistentRawReader, MdbxEnvStats, OnNewSnapshotDelegate, SnapshotHandlers, Store,
        StoreKeySpace, StoreKeySpaceReport,
    },
    store_snapshot::{RawScanRows, StoreSnapshot},
    write_store::WriteStore,
};
use crate::types::{SeekDirection, StorageItem, StorageKey};
use libmdbx::{
    Database, DatabaseOptions, Mode, PageSize, RO, ReadWriteOptions, SyncMode, TableFlags,
    Transaction, WriteFlags,
};

/// Platform-tuned `libmdbx` map mode:
/// - Linux: `WriteMap` (`MDBX_WRITEMAP`) mutates `MAP_SHARED` pages in-place without `pwrite`.
/// - Windows / non-Linux: `NoWriteMap` avoids Windows NT writable-section `MmAccessFault`
///   and `FlushViewOfFile` full-VAD stalls (measured 1.70x faster on MainNet 0..2M replay).
#[cfg(target_os = "linux")]
pub(crate) type MdbxMapMode = libmdbx::WriteMap;
#[cfg(not(target_os = "linux"))]
pub(crate) type MdbxMapMode = libmdbx::NoWriteMap;
use parking_lot::Mutex;
use std::borrow::Cow;
use std::ffi::{c_int, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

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
enum SpanKeySource {
    KeyArena { offset: usize, len: usize },
    DirectSlice { ptr: *const u8, len: usize },
}

#[derive(Clone, Copy)]
struct TrackedSpan {
    key: SpanKeySource,
    value_len: usize,
    value_ptr: Option<*const u8>,
}

// SAFETY: Pointers inside `TrackedSpan` borrow `&[u8]` slices valid only during the
// synchronous call frame of `commit_tracked_and_raw_sources_impl`, cleared immediately
// after building `mutations` before any I/O or return.
unsafe impl Send for TrackedSpan {}

/// Hybrid tiered [`Store`] combining an `MDBX` B+Tree index/hot-state tier with
/// an append-only [`StaticFileStore`] cold payload tier.
pub struct MdbxStore {
    path: PathBuf,
    db: Arc<Database<MdbxMapMode>>,
    tables: MdbxTables,
    static_files: Arc<StaticFileStore>,
    tiering: TieringPolicy,
    /// `true` only when `META_KEY_TIERING` on disk proves this DB was initialized
    /// as `ColdLedgerOnly` AND the current handle also runs `ColdLedgerOnly`.
    cold_ledger_only_verified: bool,
    opening_sync_profile: MdbxSyncProfile,
    active_sync_profile: Arc<Mutex<MdbxSyncProfile>>,
    write_lock: Arc<Mutex<CommitScratch>>,
    snapshot_handlers: SnapshotHandlers,
    state_generation: Arc<AtomicU64>,
    dirty_since_sync: Arc<AtomicBool>,
    read_only: bool,
    inline_entries_written: Arc<AtomicU64>,
    cold_entries_written: Arc<AtomicU64>,
    store_token: usize,
    self_weak: OnceLock<Weak<Self>>,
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
        Self::open_inner(config)
    }

    /// Opens or creates a reference-counted [`MdbxStore`] whose `snapshot()`
    /// calls upgrade `self_weak` directly without heap-allocating a handle copy.
    pub fn open_shared(config: &MdbxConfig) -> StorageResult<Arc<Self>> {
        let arc = Arc::new(Self::open_inner(config)?);
        let _ = arc.self_weak.set(Arc::downgrade(&arc));
        Ok(arc)
    }

    fn open_inner(config: &MdbxConfig) -> StorageResult<Self> {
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
            max_tables: Some(8),
            max_readers: Some(config.max_readers),
            page_size: config.page_size.map(PageSize::Set),
            no_rdahead: true,
            no_meminit: true,
            mode,
            ..Default::default()
        };

        let db = Arc::new(
            Database::<MdbxMapMode>::open_with_options(&config.storage.path, options).map_err(
                |err| {
                    StorageError::io(format!(
                        "failed to open MDBX environment at {}: {err}",
                        config.storage.path.display()
                    ))
                },
            )?,
        );

        // Reap any stale MVCC reader slots left by a previously crashed process.
        let mut dead_readers: c_int = 0;
        // SAFETY: `db.ptr().0` is a live `MDBX_env` opened above.
        let rc_check = unsafe { mdbx_sys::mdbx_reader_check(db.ptr().0, &mut dead_readers) };
        if rc_check == mdbx_sys::MDBX_SUCCESS && dead_readers > 0 {
            tracing::warn!(
                target: "neo::storage",
                path = %config.storage.path.display(),
                dead_readers,
                "reaped stale MDBX reader slots on startup"
            );
        }

        let (tables, committed_head, persisted_tiering) =
            init_tables_and_head(&db, read_only, config.tiering)?;
        let cold_ledger_only_verified = persisted_tiering == Some(TIERING_TAG_COLD_LEDGER_ONLY)
            && matches!(config.tiering, TieringPolicy::ColdLedgerOnly { .. });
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
            tables,
            static_files,
            tiering: config.tiering,
            cold_ledger_only_verified,
            opening_sync_profile: config.sync_profile,
            active_sync_profile: Arc::new(Mutex::new(config.sync_profile)),
            write_lock: Arc::new(Mutex::new(CommitScratch::default())),
            snapshot_handlers: SnapshotHandlers::default(),
            state_generation: Arc::new(AtomicU64::new(0)),
            dirty_since_sync: Arc::new(AtomicBool::new(false)),
            read_only,
            inline_entries_written: Arc::new(AtomicU64::new(0)),
            cold_entries_written: Arc::new(AtomicU64::new(0)),
            store_token: crate::persistence::providers::next_store_token(),
            self_weak: OnceLock::new(),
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

    /// Returns the active [`TieringPolicy`] configured for this store.
    #[must_use]
    pub const fn tiering_policy(&self) -> TieringPolicy {
        self.tiering
    }

    /// Returns `(pruned_floor, active_segment_id)` for the cold segment tier.
    #[must_use]
    pub fn cold_segment_watermark(&self) -> (u32, u32) {
        (
            self.static_files.pruned_floor(),
            self.static_files.active_segment_id(),
        )
    }

    /// Records the inclusive maximum block height held in cold segment `segment_id`.
    pub fn record_cold_segment_max_height(
        &self,
        segment_id: u32,
        max_height: u32,
    ) -> StorageResult<()> {
        self.static_files
            .record_segment_max_height(segment_id, max_height)
    }

    /// Safely prunes cold Ledger segments whose indexed `max_height < keep_from_height`.
    ///
    /// Refuses unless **both** the persisted on-disk `META_KEY_TIERING` marker and
    /// the active runtime policy confirm [`TieringPolicy::ColdLedgerOnly`] so mutable
    /// contract state pointers stored under `HybridDefault` can never be orphaned
    /// (even if a legacy database is reopened with `NEO_MDBX_TIERING=cold_ledger_only`).
    pub fn prune_cold_ledger_segments_before_height(
        &self,
        keep_from_height: u32,
    ) -> StorageResult<(usize, u64)> {
        if !self.cold_ledger_only_verified
            || !matches!(self.tiering, TieringPolicy::ColdLedgerOnly { .. })
        {
            return Err(StorageError::invalid_operation(
                "height-gated cold segment pruning requires a database initialized and opened with TieringPolicy::ColdLedgerOnly",
            ));
        }
        // Flush any unsynced MDBX `META_KEY_STATIC_HEAD` before advancing durable
        // `seg_floor.meta` and unlinking segments; otherwise a crash before the
        // next sync could leave `pruned_floor > committed_head.segment_id`.
        if self.dirty_since_sync.load(Ordering::Acquire) {
            self.try_flush_durable()?;
        }
        self.static_files
            .prune_sealed_segments_before_height(keep_from_height)
    }

    fn map_mdbx_err(context: &str, err: libmdbx::Error) -> StorageError {
        StorageError::backend(format!("MDBX {context} failed: {err}"))
    }

    pub(crate) fn begin_ro_txn_resilient(
        db: &Database<MdbxMapMode>,
    ) -> libmdbx::Result<Transaction<'_, RO, MdbxMapMode>> {
        let mut attempts = 0u32;
        let mut checked_stale = false;
        loop {
            match db.begin_ro_txn() {
                Ok(txn) => return Ok(txn),
                Err(libmdbx::Error::ReadersFull) if !checked_stale => {
                    checked_stale = true;
                    let mut dead: c_int = 0;
                    // SAFETY: `db.ptr().0` is a live `MDBX_env` owned by `db`.
                    let rc = unsafe { mdbx_sys::mdbx_reader_check(db.ptr().0, &mut dead) };
                    if rc == mdbx_sys::MDBX_SUCCESS && dead > 0 {
                        tracing::warn!(
                            target: "neo::storage",
                            dead_readers = dead,
                            "reaped stale MDBX reader slots after ReadersFull"
                        );
                    }
                }
                Err(libmdbx::Error::ReadersFull) if attempts < 25 => {
                    attempts += 1;
                    // Bounded <= 50ms total backoff so async workers never stall for seconds.
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Queries live `MDBX` map geometry and reader-slot usage.
    #[must_use]
    pub fn env_stats(&self) -> Option<MdbxEnvStats> {
        let mut info = std::mem::MaybeUninit::<mdbx_sys::MDBX_envinfo>::zeroed();
        // SAFETY: `self.db.ptr().0` is a live `MDBX_env` and `info` has exact struct size.
        let rc = unsafe {
            mdbx_sys::mdbx_env_info_ex(
                self.db.ptr().0,
                std::ptr::null(),
                info.as_mut_ptr(),
                std::mem::size_of::<mdbx_sys::MDBX_envinfo>(),
            )
        };
        if rc != mdbx_sys::MDBX_SUCCESS {
            tracing::warn!(target: "neo::storage", rc, "mdbx_env_info_ex failed");
            return None;
        }
        // SAFETY: `mdbx_env_info_ex` succeeded and initialized `info`.
        let info = unsafe { info.assume_init() };
        let used_pages = info.mi_last_pgno.saturating_add(1);
        let map_used_bytes = used_pages
            .saturating_mul(u64::from(info.mi_dxb_pagesize))
            .max(info.mi_dxb_fsize);
        let map_max_bytes = if info.mi_geo.upper > 0 {
            info.mi_geo.upper
        } else {
            info.mi_mapsize
        };
        Some(MdbxEnvStats {
            map_used_bytes,
            map_max_bytes,
            readers_used: info.mi_numreaders,
            readers_max: info.mi_maxreaders,
        })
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
        // SAFETY: `self.db.ptr().0` is a live `MDBX_env` owned by `self.db` for this call.
        let rc_clear = unsafe { mdbx_sys::mdbx_env_set_flags(self.db.ptr().0, clear_mask, false) };
        if rc_clear != 0 {
            return Err(StorageError::backend(format!(
                "mdbx_env_set_flags(clear) failed with rc={rc_clear}"
            )));
        }

        let set_flags = match target {
            MdbxSyncProfile::Durable => 0,
            MdbxSyncProfile::CatchUp => mdbx_sys::MDBX_SAFE_NOSYNC as mdbx_sys::MDBX_env_flags_t,
            MdbxSyncProfile::FastSync => {
                mdbx_sys::MDBX_UTTERLY_NOSYNC as mdbx_sys::MDBX_env_flags_t
            }
        };
        if set_flags != 0 {
            // SAFETY: `self.db.ptr().0` is a live `MDBX_env` owned by `self.db` for this call.
            let rc_set = unsafe { mdbx_sys::mdbx_env_set_flags(self.db.ptr().0, set_flags, true) };
            if rc_set != 0 {
                return Err(StorageError::backend(format!(
                    "mdbx_env_set_flags(set) failed with rc={rc_set}"
                )));
            }
        }

        // Update tracked profile immediately to match the environment flags already set above.
        *active = target;
        if target == MdbxSyncProfile::Durable && self.dirty_since_sync.load(Ordering::Acquire) {
            self.static_files.sync()?;
            self.db
                .sync(true)
                .map_err(|err| Self::map_mdbx_err("sync", err))?;
            self.dirty_since_sync.store(false, Ordering::Release);
        }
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
        let CommitScratch {
            cold_indices,
            val_buf,
            ..
        } = &mut *scratch;
        self.commit_sorted_mutations_locked(
            cold_indices,
            val_buf,
            mutations,
            force_durable,
            profiler,
        )
    }

    fn commit_sorted_mutations_locked(
        &self,
        cold_indices: &mut Vec<usize>,
        val_buf: &mut Vec<u8>,
        mutations: &[(&[u8], Option<&[u8]>)],
        force_durable: bool,
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> StorageResult<()> {
        let active_profile = *self.active_sync_profile.lock();
        let durable_commit = force_durable || active_profile == MdbxSyncProfile::Durable;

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
                // If earlier relaxed-profile commits left unsynced cold segments,
                // flush them before a durable inline commit clears `dirty_since_sync`
                // so MDBX never points to unsynced OS-cached cold segments.
                if durable_commit && self.dirty_since_sync.load(Ordering::Acquire) {
                    self.static_files.sync()?;
                }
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

            write_mutations_to_tables(
                txn_raw,
                self.tables,
                mutations,
                cold_indices,
                &cold_refs,
                val_buf,
            )?;

            if let Some(head) = new_static_head {
                put_raw_with_dbi(
                    txn_raw,
                    self.tables.meta,
                    META_KEY_STATIC_HEAD,
                    &head.encode(),
                )?;
            }

            txn.commit()
                .map_err(|err| StorageError::commit_failed(format!("MDBX commit failed: {err}")))?;
            Ok(())
        })();
        if let Err(err) = db_write_result {
            if new_static_head.is_some()
                && let Err(rb_err) = self
                    .static_files
                    .rollback_uncommitted_tail(prev_static_head)
            {
                tracing::error!(
                    target: "neo::storage",
                    path = %self.path.display(),
                    error = %rb_err,
                    commit_error = %err,
                    "failed rolling back uncommitted StaticFileStore tail after MDBX commit failure"
                );
            }
            return Err(err);
        }
        if new_static_head.is_some() {
            self.static_files.commit_sealed_segments();
        }

        // Only run post-commit sync AFTER the rollback guard so a failed sync never truncates
        // cold data whose StaticFileRef pointers were already committed in MDBX.
        if durable_commit && active_profile != MdbxSyncProfile::Durable {
            self.db
                .sync(true)
                .map_err(|err| Self::map_mdbx_err("sync durable override", err))?;
        }
        if durable_commit {
            self.dirty_since_sync.store(false, Ordering::Release);
        } else {
            self.dirty_since_sync.store(true, Ordering::Release);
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

        Ok(())
    }

    /// A raw, strictly ordered run has no duplicate or tracked keys to merge.
    /// Reuse the ordinary logical commit so tiering, durability, and cleanup
    /// stay identical. Other inputs keep the stable last-writer-wins path.
    fn try_commit_ordered_puts<'a>(
        &self,
        puts: impl ExactSizeIterator<Item = (&'a [u8], &'a [u8])> + Clone,
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        if puts.len() < BULK_WRITE_ROWS || !puts.clone().is_sorted_by(|a, b| a.0 < b.0) {
            return None;
        }
        let mutations: Vec<_> = puts.map(|(key, value)| (key, Some(value))).collect();
        Some(self.apply_sorted_mutations(&mutations, false, profiler))
    }

    fn commit_tracked_and_raw_sources_impl(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_arena: Option<&crate::persistence::data_cache::RawWriteArena>,
        owned_puts: &[(Vec<u8>, Vec<u8>)],
        singletons: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> StorageResult<()> {
        let arena_len = raw_arena.map_or(
            0,
            crate::persistence::data_cache::trackable::RawWriteArena::len,
        );
        let total_len = entries.len() + arena_len + owned_puts.len() + singletons.len();
        if total_len == 0 {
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
        spans.reserve(total_len);

        // Push in canonical last-write-wins order:
        // tracked entries -> bulk raw arena -> owned raw puts -> singleton puts.
        // Rust's `slice::sort_by` is stable so duplicate keys preserve this order.
        for (key, value) in entries.iter() {
            let offset = key_arena.len();
            key.with_serialized_bytes(|raw| key_arena.extend_from_slice(raw));
            let len = key_arena.len() - offset;
            spans.push(TrackedSpan {
                key: SpanKeySource::KeyArena { offset, len },
                value_len: value.map_or(0, <[u8]>::len),
                value_ptr: value.map(<[u8]>::as_ptr),
            });
        }

        if let Some(arena) = raw_arena {
            for (k, v) in arena.iter() {
                spans.push(TrackedSpan {
                    key: SpanKeySource::DirectSlice {
                        ptr: k.as_ptr(),
                        len: k.len(),
                    },
                    value_len: v.len(),
                    value_ptr: Some(v.as_ptr()),
                });
            }
        }

        for (k, v) in owned_puts.iter().chain(singletons.iter()) {
            spans.push(TrackedSpan {
                key: SpanKeySource::DirectSlice {
                    ptr: k.as_ptr(),
                    len: k.len(),
                },
                value_len: v.len(),
                value_ptr: Some(v.as_ptr()),
            });
        }

        let span_key = |span: &TrackedSpan| -> &[u8] {
            match span.key {
                SpanKeySource::KeyArena { offset, len } => &key_arena[offset..offset + len],
                SpanKeySource::DirectSlice { ptr, len } => {
                    if len == 0 {
                        &[]
                    } else {
                        // SAFETY: `raw_arena`, `owned_puts`, and `singletons` remain
                        // immutably borrowed for the entire duration of this function.
                        unsafe { std::slice::from_raw_parts(ptr, len) }
                    }
                }
            }
        };

        // Logical keys already sort in exact physical MDBX order within every table:
        // `State`, `Ledger`, `Mpt`, and `Other` store logical bytes directly, and
        // `LedgerHashIdx` encodes its 4-byte height big-endian at bytes `5..9`,
        // so plain lexicographic order sorts `LedgerHashIdx` heights strictly ascending.
        spans.sort_by(|lhs, rhs| span_key(lhs).cmp(span_key(rhs)));

        let mut mutations: smallvec::SmallVec<[(&[u8], Option<&[u8]>); 64]> =
            smallvec::SmallVec::with_capacity(spans.len());
        for span in spans.iter() {
            let key_slice = span_key(span);
            let val_opt = span.value_ptr.map(|ptr| {
                if span.value_len == 0 {
                    &[][..]
                } else {
                    // SAFETY: Every pointer originates from `&[u8]` inside `entries`,
                    // `raw_arena`, `owned_puts`, or `singletons` alive for this frame.
                    unsafe { std::slice::from_raw_parts(ptr, span.value_len) }
                }
            });
            if let Some((last_key, last_val)) = mutations.last_mut()
                && *last_key == key_slice
            {
                *last_val = val_opt;
            } else {
                mutations.push((key_slice, val_opt));
            }
        }
        // Clear raw pointers immediately before any fallible I/O so `scratch.spans`
        // can never retain stale pointers across calls.
        spans.clear();

        self.commit_sorted_mutations_locked(cold_indices, val_buf, &mutations, false, profiler)
    }

    fn commit_raw_arena_and_deletes_impl(
        &self,
        puts: &crate::persistence::data_cache::RawWriteArena,
        deletes: &[Vec<u8>],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> StorageResult<()> {
        let total_len = puts.len() + deletes.len();
        if total_len == 0 {
            return Ok(());
        }
        if self.read_only {
            return Err(StorageError::ReadOnly);
        }

        let mut scratch = self.write_lock.lock();
        let CommitScratch {
            val_buf,
            cold_indices,
            spans,
            ..
        } = &mut *scratch;
        spans.clear();
        spans.reserve(total_len);

        // Push deletes first, then puts: stable sort preserves last-write-wins so a
        // put overrides a delete for the same key (e.g., PathTrie recreated path).
        for key in deletes {
            spans.push(TrackedSpan {
                key: SpanKeySource::DirectSlice {
                    ptr: key.as_ptr(),
                    len: key.len(),
                },
                value_len: 0,
                value_ptr: None,
            });
        }
        for (k, v) in puts.iter() {
            spans.push(TrackedSpan {
                key: SpanKeySource::DirectSlice {
                    ptr: k.as_ptr(),
                    len: k.len(),
                },
                value_len: v.len(),
                value_ptr: Some(v.as_ptr()),
            });
        }

        let span_key = |span: &TrackedSpan| -> &[u8] {
            match span.key {
                SpanKeySource::DirectSlice { ptr, len } => {
                    if len == 0 {
                        &[]
                    } else {
                        // SAFETY: `puts` and `deletes` remain immutably borrowed for this frame.
                        unsafe { std::slice::from_raw_parts(ptr, len) }
                    }
                }
                SpanKeySource::KeyArena { .. } => unreachable!("only DirectSlice spans pushed"),
            }
        };

        spans.sort_by(|lhs, rhs| span_key(lhs).cmp(span_key(rhs)));

        let mut mutations: smallvec::SmallVec<[(&[u8], Option<&[u8]>); 64]> =
            smallvec::SmallVec::with_capacity(spans.len());
        for span in spans.iter() {
            let key_slice = span_key(span);
            let val_opt = span.value_ptr.map(|ptr| {
                if span.value_len == 0 {
                    &[][..]
                } else {
                    // SAFETY: Every pointer originates from `&[u8]` inside `puts` alive for this frame.
                    unsafe { std::slice::from_raw_parts(ptr, span.value_len) }
                }
            });
            if let Some((last_key, last_val)) = mutations.last_mut()
                && *last_key == key_slice
            {
                *last_val = val_opt;
            } else {
                mutations.push((key_slice, val_opt));
            }
        }
        spans.clear();

        self.commit_sorted_mutations_locked(cold_indices, val_buf, &mutations, false, profiler)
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
    #[inline]
    fn store_token(&self) -> usize {
        self.store_token
    }

    fn try_get(&self, key: &Vec<u8>) -> Option<Vec<u8>> {
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        get_logical_with_tables(txn.txn().0, self.tables, key, &self.static_files)
    }

    fn try_multi_get(&self, keys: &[Vec<u8>]) -> Vec<Option<Vec<u8>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        let txn_raw = txn.txn().0;
        keys.iter()
            .map(|key| get_logical_with_tables(txn_raw, self.tables, key, &self.static_files))
            .collect()
    }

    fn find(
        &self,
        key_prefix: Option<&Vec<u8>>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        Box::new(MdbxRangeIter::new(
            Arc::clone(&self.db),
            self.tables,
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
            self.tables,
            Arc::clone(&self.static_files),
            (!lower.is_empty()).then_some(lower.as_slice()),
            upper.as_deref(),
            SeekDirection::Backward,
        ))
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for MdbxStore {
    #[inline]
    fn store_token(&self) -> usize {
        self.store_token
    }

    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        // FAIL-CLOSED: `ReadOnlyStoreGeneric` is infallible; returning `None` on
        // an unrecoverable MDBX read-txn error (after 500 `ReadersFull` retries)
        // would disguise an existing ledger key as absent and risk a state fork.
        // Non-consensus callers may use `ReadOnlyStore::try_get_checked`.
        self.try_get_checked(key).expect("MDBX begin_ro_txn")
    }

    fn try_multi_get(&self, keys: &[StorageKey]) -> Vec<Option<StorageItem>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        let txn_raw = txn.txn().0;
        keys.iter()
            .map(|key| {
                let mut item = None;
                key.with_serialized_bytes(|raw| {
                    let _ = with_logical_with_tables(
                        txn_raw,
                        self.tables,
                        raw,
                        &self.static_files,
                        |bytes| {
                            item = Some(StorageItem::from_slice(bytes));
                        },
                    );
                });
                item
            })
            .collect()
    }

    fn contains(&self, key: &StorageKey) -> bool {
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        let txn_raw = txn.txn().0;
        key.with_serialized_bytes(|raw| {
            contains_logical_with_tables(txn_raw, self.tables, raw, &self.static_files)
        })
    }

    fn find(
        &self,
        key_prefix: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        let prefix_bytes = key_prefix.map(StorageKey::to_array);
        let iter = MdbxRangeIter::new(
            Arc::clone(&self.db),
            self.tables,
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
            self.tables,
            Arc::clone(&self.static_files),
            (!lower.is_empty()).then_some(lower.as_slice()),
            upper.as_deref(),
            SeekDirection::Backward,
        );
        Box::new(iter.map(|(k, v)| (StorageKey::from_bytes(&k), StorageItem::from_bytes(v))))
    }
}

impl ReadOnlyStore for MdbxStore {
    fn try_get_checked(&self, key: &StorageKey) -> StorageResult<Option<StorageItem>> {
        let txn = Self::begin_ro_txn_resilient(&self.db)
            .map_err(|err| Self::map_mdbx_err("begin_ro_txn(try_get)", err))?;
        let txn_raw = txn.txn().0;
        let mut item = None;
        key.with_serialized_bytes(|raw| {
            let _ =
                with_logical_with_tables(txn_raw, self.tables, raw, &self.static_files, |bytes| {
                    item = Some(StorageItem::from_slice(bytes));
                });
        });
        Ok(item)
    }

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
            self.tables,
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

/// One read transaction shared by every point lookup in a raw RPC query.
struct MdbxRawReader<'db> {
    store: &'db MdbxStore,
    tx: Mutex<Transaction<'db, RO, MdbxMapMode>>,
    epoch: u64,
}

impl ConsistentRawReader for MdbxRawReader<'_> {
    fn with_raw_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        // Raw libmdbx calls on a single transaction must be serialized. Once
        // mdbx_get has returned, the RO transaction pins the bytes until the
        // reader is dropped. Unlock before invoking a possibly nested visitor.
        let tx = self.tx.lock();
        with_logical_with_tables(
            tx.txn().0,
            self.store.tables,
            key,
            &self.store.static_files,
            |bytes| {
                drop(tx);
                visitor(bytes);
            },
        )
        .is_some()
    }

    fn view_id(&self) -> Option<(usize, u64)> {
        (self.store.store_token != 0 && self.epoch != 0)
            .then_some((self.store.store_token, self.epoch))
    }
}

impl Store for MdbxStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        // FAIL-CLOSED: non-consensus callers may use `Store::try_snapshot`.
        self.try_snapshot()
            .expect("failed to begin MDBX read-only transaction for snapshot")
    }

    fn try_snapshot(&self) -> StorageResult<Arc<dyn StoreSnapshot>> {
        let tx = Self::begin_ro_txn_resilient(&self.db)
            .map_err(|err| Self::map_mdbx_err("begin_ro_txn(snapshot)", err))?;
        let store_arc = self
            .self_weak
            .get()
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| Arc::new(self.clone_shared_handle()));
        let snapshot = Arc::new(MdbxSnapshot::new(
            Arc::clone(&self.db),
            self.tables,
            store_arc,
            Arc::clone(&self.static_files),
            tx,
            self.store_token,
        ));
        let trait_snapshot: Arc<dyn StoreSnapshot> = snapshot;
        self.snapshot_handlers
            .trigger(self, Arc::clone(&trait_snapshot));
        Ok(trait_snapshot)
    }

    fn with_consistent_raw_reader(&self, f: &mut dyn FnMut(&dyn ConsistentRawReader)) -> bool {
        let Ok(tx) = Self::begin_ro_txn_resilient(&self.db) else {
            // The caller's fallible snapshot path reports persistent backend errors.
            return false;
        };
        f(&MdbxRawReader {
            store: self,
            epoch: tx.id(),
            tx: Mutex::new(tx),
        });
        true
    }

    fn with_raw_value_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> bool {
        let txn = Self::begin_ro_txn_resilient(&self.db).expect("MDBX begin_ro_txn");
        with_logical_with_tables(txn.txn().0, self.tables, key, &self.static_files, |bytes| {
            visitor(bytes);
        })
        .is_some()
    }

    fn is_memory_mapped(&self) -> bool {
        true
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
        if !self.dirty_since_sync.load(Ordering::Acquire) {
            return;
        }
        if let Err(err) = self.try_flush_durable() {
            tracing::error!(
                target: "neo::storage",
                path = %self.path.display(),
                error = %err,
                "MDBX durable flush failed"
            );
        }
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

    fn supports_direct_commit(&self) -> bool {
        true
    }

    fn checkpoint(&self, target: &Path) -> StorageResult<()> {
        if target.exists() {
            return Err(StorageError::invalid_operation(format!(
                "checkpoint path {} already exists",
                target.display()
            )));
        }

        fs::create_dir_all(target).map_err(|err| {
            StorageError::io(format!(
                "failed to create checkpoint directory {}: {err}",
                target.display()
            ))
        })?;

        let result: StorageResult<()> = (|| {
            // Briefly hold `write_lock` only to anchor a consistent `(txn, committed_head)`
            // snapshot and pin the static-file segments before releasing `write_lock`.
            // Both `mdbx_txn_copy2pathname` and `static_files.checkpoint` then run lock-free
            // alongside concurrent writers.
            let (txn, committed_head, _pin) = {
                let _guard = self.write_lock.lock();
                let txn = Self::begin_ro_txn_resilient(&self.db)
                    .map_err(|err| Self::map_mdbx_err("checkpoint begin_ro_txn", err))?;
                let committed_head = read_static_head(&txn)?;
                let pin = self.static_files.pin_committed_head(committed_head);
                (txn, committed_head, pin)
            };

            let mdbx_dest = target.join("mdbx.dat");
            copy_mdbx_txn(txn.txn().0, &mdbx_dest)?;
            // Release the MVCC reader slot as soon as the hot DB copy finishes so
            // page recycling resumes while cold static segments are still copying.
            drop(txn);

            self.static_files
                .checkpoint(&target.join("static"), committed_head)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(target);
        }
        result
    }

    fn key_space_sizes(&self, prefix_len: usize) -> StorageResult<StoreKeySpaceReport> {
        let txn = Self::begin_ro_txn_resilient(&self.db)
            .map_err(|err| Self::map_mdbx_err("key_space_sizes begin_ro_txn", err))?;

        let mut report = StoreKeySpaceReport::default();
        let mut grouped = std::collections::BTreeMap::<Vec<u8>, (u64, u64)>::new();

        for table in ALL_DATA_TABLES {
            let mut cursor = ReadCursor::open(&txn, self.tables.dbi(table));
            let mut item = cursor.first();
            while let Some((phys_key, tagged)) = item {
                let val_len = logical_value_len(tagged, &self.static_files)?;
                with_logical_key(table, phys_key, |key| {
                    let entry_bytes = (key.len() as u64).saturating_add(val_len);
                    report.entries = report.entries.saturating_add(1);
                    report.bytes = report.bytes.saturating_add(entry_bytes);
                    let group_prefix = if prefix_len == 0 || key.len() <= prefix_len {
                        key
                    } else {
                        &key[..prefix_len]
                    };
                    let slot = grouped.entry(group_prefix.to_vec()).or_insert((0, 0));
                    slot.0 = slot.0.saturating_add(1);
                    slot.1 = slot.1.saturating_add(entry_bytes);
                });
                item = cursor.next();
            }
        }

        report.groups = grouped
            .into_iter()
            .map(|(prefix, (entries, bytes))| StoreKeySpace {
                prefix,
                entries,
                bytes,
            })
            .collect();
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

    fn cold_segment_watermark(&self) -> Option<(u32, u32)> {
        Some(self.cold_segment_watermark())
    }

    fn record_cold_segment_max_height(
        &self,
        segment_id: u32,
        max_height: u32,
    ) -> StorageResult<()> {
        self.record_cold_segment_max_height(segment_id, max_height)
    }

    fn prune_cold_ledger_segments_before_height(
        &self,
        keep_from_height: u32,
    ) -> StorageResult<(usize, u64)> {
        self.prune_cold_ledger_segments_before_height(keep_from_height)
    }

    fn commit_tracked_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        Some(self.commit_tracked_and_raw_sources_impl(entries, None, &[], &[], profiler))
    }

    fn commit_tracked_and_raw_entries(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        if entries.is_empty()
            && let Some(result) = self.try_commit_ordered_puts(
                raw_puts.iter().map(|(k, v)| (k.as_slice(), v.as_slice())),
                profiler,
            )
        {
            return Some(result);
        }
        Some(self.commit_tracked_and_raw_sources_impl(entries, None, raw_puts, &[], profiler))
    }

    fn commit_tracked_and_raw_arena(
        &self,
        entries: &mut [(&StorageKey, Option<&[u8]>)],
        raw_puts: &crate::persistence::data_cache::RawWriteArena,
        owned_puts: &[(Vec<u8>, Vec<u8>)],
        singletons: &[(Vec<u8>, Vec<u8>)],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        Some(self.commit_tracked_and_raw_sources_impl(
            entries,
            Some(raw_puts),
            owned_puts,
            singletons,
            profiler,
        ))
    }

    fn supports_raw_arena_commit(&self) -> bool {
        true
    }

    fn commit_raw_arena_and_deletes(
        &self,
        puts: &crate::persistence::data_cache::RawWriteArena,
        deletes: &[Vec<u8>],
        profiler: Option<&dyn StoreCommitProfiler>,
    ) -> Option<StorageResult<()>> {
        if deletes.is_empty()
            && let Some(result) = self.try_commit_ordered_puts(puts.iter(), profiler)
        {
            return Some(result);
        }
        Some(self.commit_raw_arena_and_deletes_impl(puts, deletes, profiler))
    }

    fn mdbx_stats(&self) -> Option<MdbxEnvStats> {
        self.env_stats()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Drop for MdbxStore {
    fn drop(&mut self) {
        // Only the final `MdbxStore` handle owning the shared MDBX environment performs
        // best-effort final sync when dirty writes remain (e.g., CatchUp/FastSync error paths).
        // Check `dirty_since_sync` (owned exclusively by `MdbxStore` handles) rather than `db`
        // so a lingering `MdbxRangeIter` holding `Arc<Database>` never suppresses final sync.
        if self.read_only
            || Arc::strong_count(&self.dirty_since_sync) != 1
            || !self.dirty_since_sync.load(Ordering::Acquire)
        {
            return;
        }
        if let Err(err) = self.static_files.sync() {
            tracing::error!(
                target: "neo::storage",
                path = %self.path.display(),
                error = %err,
                "MDBX drop static_files sync failed"
            );
        }
        if let Err(err) = self.db.sync(true) {
            tracing::error!(
                target: "neo::storage",
                path = %self.path.display(),
                error = %err,
                "MDBX drop db sync failed"
            );
        } else {
            self.dirty_since_sync.store(false, Ordering::Release);
        }
    }
}

impl MdbxStore {
    fn clone_shared_handle(&self) -> Self {
        let self_weak = OnceLock::new();
        if let Some(existing) = self.self_weak.get() {
            let _ = self_weak.set(existing.clone());
        }
        Self {
            path: self.path.clone(),
            db: Arc::clone(&self.db),
            tables: self.tables,
            static_files: Arc::clone(&self.static_files),
            tiering: self.tiering,
            cold_ledger_only_verified: self.cold_ledger_only_verified,
            opening_sync_profile: self.opening_sync_profile,
            active_sync_profile: Arc::clone(&self.active_sync_profile),
            write_lock: Arc::clone(&self.write_lock),
            snapshot_handlers: SnapshotHandlers::default(),
            state_generation: Arc::clone(&self.state_generation),
            dirty_since_sync: Arc::clone(&self.dirty_since_sync),
            read_only: self.read_only,
            inline_entries_written: Arc::clone(&self.inline_entries_written),
            cold_entries_written: Arc::clone(&self.cold_entries_written),
            store_token: self.store_token,
            self_weak,
        }
    }
    /// Returns whether this MDBX store was opened in read-only mode.
    #[inline]
    #[must_use]
    pub(super) const fn is_read_only(&self) -> bool {
        self.read_only
    }

    #[cfg(test)]
    pub(super) fn static_files_for_test(&self) -> &StaticFileStore {
        &self.static_files
    }

    #[cfg(test)]
    pub(super) fn dirty_since_sync_for_test(&self) -> bool {
        self.dirty_since_sync.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn has_self_weak_for_test(&self) -> bool {
        self.self_weak.get().and_then(Weak::upgrade).is_some()
    }
}

fn sync_mode_for(profile: MdbxSyncProfile) -> SyncMode {
    match profile {
        MdbxSyncProfile::Durable => SyncMode::Durable,
        MdbxSyncProfile::CatchUp => SyncMode::SafeNoSync,
        MdbxSyncProfile::FastSync => SyncMode::UtterlyNoSync,
    }
}

fn tiering_tag(policy: TieringPolicy) -> u8 {
    match policy {
        TieringPolicy::HybridDefault { .. } => TIERING_TAG_HYBRID,
        TieringPolicy::ColdLedgerOnly { .. } => TIERING_TAG_COLD_LEDGER_ONLY,
        TieringPolicy::InlineOnly => TIERING_TAG_INLINE_ONLY,
    }
}

fn validate_schema_version_bytes(bytes: &[u8]) -> StorageResult<()> {
    let raw: [u8; 4] = bytes.try_into().map_err(|_| {
        StorageError::serialization(format!(
            "corrupt MDBX schema version length {} (expected 4)",
            bytes.len()
        ))
    })?;
    let found = u32::from_le_bytes(raw);
    if found != SCHEMA_VERSION {
        return Err(StorageError::serialization(format!(
            "unsupported MDBX schema version {found} (this build supports {SCHEMA_VERSION})"
        )));
    }
    Ok(())
}

fn init_tables_and_head(
    db: &Database<MdbxMapMode>,
    read_only: bool,
    opening_tiering: TieringPolicy,
) -> StorageResult<(MdbxTables, StaticFileHead, Option<u8>)> {
    if read_only {
        let txn = db
            .begin_ro_txn()
            .map_err(|err| MdbxStore::map_mdbx_err("init begin_ro_txn", err))?;
        let meta_tbl = txn
            .open_table(META_TABLE_NAME)
            .map_err(|err| MdbxStore::map_mdbx_err("init open meta table", err))?;
        if let Some(version_bytes) = txn
            .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_VERSION)
            .map_err(|err| MdbxStore::map_mdbx_err("init get version", err))?
        {
            validate_schema_version_bytes(&version_bytes)?;
        }
        let state_tbl = txn
            .open_table(STATE_TABLE_NAME)
            .map_err(|err| MdbxStore::map_mdbx_err("init open state table", err))?;
        let ledger_hash_idx_tbl = txn
            .open_table(LEDGER_HASH_IDX_TABLE_NAME)
            .map_err(|err| MdbxStore::map_mdbx_err("init open ledger_hash_idx table", err))?;
        let ledger_tbl = txn
            .open_table(LEDGER_TABLE_NAME)
            .map_err(|err| MdbxStore::map_mdbx_err("init open ledger table", err))?;
        let mpt_tbl = txn
            .open_table(MPT_TABLE_NAME)
            .map_err(|err| MdbxStore::map_mdbx_err("init open mpt table", err))?;
        let other_tbl = txn
            .open_table(OTHER_TABLE_NAME)
            .map_err(|err| MdbxStore::map_mdbx_err("init open other table", err))?;
        let tables = MdbxTables {
            state: state_tbl.dbi(),
            ledger_hash_idx: ledger_hash_idx_tbl.dbi(),
            ledger: ledger_tbl.dbi(),
            mpt: mpt_tbl.dbi(),
            other: other_tbl.dbi(),
            meta: meta_tbl.dbi(),
        };
        let head = read_static_head(&txn)?;
        let persisted_tiering = txn
            .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_TIERING)
            .map_err(|err| MdbxStore::map_mdbx_err("init get tiering", err))?
            .and_then(|bytes| bytes.first().copied());
        return Ok((tables, head, persisted_tiering));
    }

    let txn = db
        .begin_rw_txn()
        .map_err(|err| MdbxStore::map_mdbx_err("init begin_rw_txn", err))?;
    let state_tbl = txn
        .create_table(STATE_TABLE_NAME, TableFlags::empty())
        .map_err(|err| MdbxStore::map_mdbx_err("init create state table", err))?;
    let ledger_hash_idx_tbl = txn
        .create_table(LEDGER_HASH_IDX_TABLE_NAME, TableFlags::INTEGER_KEY)
        .map_err(|err| MdbxStore::map_mdbx_err("init create ledger_hash_idx table", err))?;
    let ledger_tbl = txn
        .create_table(LEDGER_TABLE_NAME, TableFlags::empty())
        .map_err(|err| MdbxStore::map_mdbx_err("init create ledger table", err))?;
    let mpt_tbl = txn
        .create_table(MPT_TABLE_NAME, TableFlags::empty())
        .map_err(|err| MdbxStore::map_mdbx_err("init create mpt table", err))?;
    let other_tbl = txn
        .create_table(OTHER_TABLE_NAME, TableFlags::empty())
        .map_err(|err| MdbxStore::map_mdbx_err("init create other table", err))?;
    let meta_tbl = txn
        .create_table(META_TABLE_NAME, TableFlags::empty())
        .map_err(|err| MdbxStore::map_mdbx_err("init create meta table", err))?;

    match txn
        .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_VERSION)
        .map_err(|err| MdbxStore::map_mdbx_err("init get version", err))?
    {
        Some(version_bytes) => {
            validate_schema_version_bytes(&version_bytes)?;
        }
        None => {
            let has_tiering = txn
                .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_TIERING)
                .map_err(|err| MdbxStore::map_mdbx_err("init check tiering", err))?
                .is_some();
            let has_head = txn
                .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_STATIC_HEAD)
                .map_err(|err| MdbxStore::map_mdbx_err("init check static_head", err))?
                .is_some();
            let mut has_data = false;
            for tbl in [
                &state_tbl,
                &ledger_hash_idx_tbl,
                &ledger_tbl,
                &mpt_tbl,
                &other_tbl,
            ] {
                if txn
                    .cursor(tbl)
                    .map_err(|err| MdbxStore::map_mdbx_err("init data cursor", err))?
                    .first::<Cow<'_, [u8]>, Cow<'_, [u8]>>()
                    .map_err(|err| MdbxStore::map_mdbx_err("init check data empty", err))?
                    .is_some()
                {
                    has_data = true;
                    break;
                }
            }
            if has_tiering || has_head || has_data {
                return Err(StorageError::serialization(
                    "existing MDBX database is missing schema version metadata",
                ));
            }
            txn.put(
                &meta_tbl,
                META_KEY_VERSION,
                SCHEMA_VERSION.to_le_bytes(),
                WriteFlags::UPSERT,
            )
            .map_err(|err| MdbxStore::map_mdbx_err("init put version", err))?;
            txn.put(
                &meta_tbl,
                META_KEY_TIERING,
                [tiering_tag(opening_tiering)],
                WriteFlags::UPSERT,
            )
            .map_err(|err| MdbxStore::map_mdbx_err("init put tiering", err))?;
        }
    }
    let persisted_tiering = txn
        .get::<Cow<'_, [u8]>>(&meta_tbl, META_KEY_TIERING)
        .map_err(|err| MdbxStore::map_mdbx_err("init get tiering", err))?
        .and_then(|bytes| bytes.first().copied());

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

    txn.prime_for_permaopen(state_tbl);
    txn.prime_for_permaopen(ledger_hash_idx_tbl);
    txn.prime_for_permaopen(ledger_tbl);
    txn.prime_for_permaopen(mpt_tbl);
    txn.prime_for_permaopen(other_tbl);
    txn.prime_for_permaopen(meta_tbl);
    let (_, tables) = txn
        .commit_and_rebind_open_dbs()
        .map_err(|err| MdbxStore::map_mdbx_err("init commit", err))?;
    Ok((
        MdbxTables {
            state: tables[0].dbi(),
            ledger_hash_idx: tables[1].dbi(),
            ledger: tables[2].dbi(),
            mpt: tables[3].dbi(),
            other: tables[4].dbi(),
            meta: tables[5].dbi(),
        },
        head,
        persisted_tiering,
    ))
}

fn read_static_head<K: libmdbx::TransactionKind>(
    txn: &Transaction<'_, K, MdbxMapMode>,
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

fn copy_mdbx_txn(txn: *mut mdbx_sys::MDBX_txn, dest_file: &Path) -> StorageResult<()> {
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
        // SAFETY: `txn` is a live read-only `MDBX_txn` and `wide` is NUL-terminated UTF-16 valid for the call.
        unsafe { mdbx_sys::mdbx_txn_copy2pathnameW(txn, wide.as_ptr(), flags) }
    };
    #[cfg(unix)]
    let rc: c_int = {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let c_path = CString::new(dest_file.as_os_str().as_bytes())
            .map_err(|_| StorageError::invalid_operation("checkpoint path contains NUL byte"))?;
        // SAFETY: `txn` is a live read-only `MDBX_txn` and `c_path` is a valid NUL-terminated C string.
        unsafe { mdbx_sys::mdbx_txn_copy2pathname(txn, c_path.as_ptr(), flags) }
    };
    if rc != 0 {
        return Err(StorageError::io(format!(
            "mdbx_txn_copy2pathname to {} failed with rc={rc}",
            dest_file.display()
        )));
    }
    Ok(())
}

/// Reusable RW B+Tree cursor amortizing cursor allocation and path descent
/// across sorted batch writes inside one MDBX transaction.
struct WriteCursor {
    raw: *mut mdbx_sys::MDBX_cursor,
}

impl WriteCursor {
    #[inline]
    fn open(txn: *mut mdbx_sys::MDBX_txn, dbi: mdbx_sys::MDBX_dbi) -> StorageResult<Self> {
        let mut cursor: *mut mdbx_sys::MDBX_cursor = std::ptr::null_mut();
        // SAFETY: `txn` is an active RW transaction on live `dbi`.
        let rc = unsafe { mdbx_sys::mdbx_cursor_open(txn, dbi, &mut cursor) };
        if rc != mdbx_sys::MDBX_SUCCESS || cursor.is_null() {
            return Err(StorageError::backend(format!(
                "MDBX mdbx_cursor_open failed with rc={rc}"
            )));
        }
        Ok(Self { raw: cursor })
    }

    #[inline]
    fn last_u32_key(&self) -> StorageResult<Option<u32>> {
        let mut key_val = mdbx_sys::MDBX_val {
            iov_len: 0,
            iov_base: std::ptr::null_mut(),
        };
        let mut data_val = mdbx_sys::MDBX_val {
            iov_len: 0,
            iov_base: std::ptr::null_mut(),
        };
        // SAFETY: `self.raw` is open on an `MDBX_INTEGERKEY` table holding 4-byte `u32` keys.
        let rc = unsafe {
            mdbx_sys::mdbx_cursor_get(self.raw, &mut key_val, &mut data_val, mdbx_sys::MDBX_LAST)
        };
        match rc {
            mdbx_sys::MDBX_SUCCESS if key_val.iov_len == 4 => {
                // SAFETY: `iov_base` points to 4 valid bytes for the active RW txn.
                let bytes = unsafe { std::slice::from_raw_parts(key_val.iov_base as *const u8, 4) };
                Ok(Some(u32::from_ne_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3],
                ])))
            }
            mdbx_sys::MDBX_NOTFOUND => Ok(None),
            mdbx_sys::MDBX_SUCCESS => Err(StorageError::serialization(format!(
                "corrupt ledger_hash_idx key length {} (expected 4)",
                key_val.iov_len
            ))),
            other => Err(StorageError::backend(format!(
                "MDBX mdbx_cursor_get(MDBX_LAST) failed with rc={other}"
            ))),
        }
    }

    #[inline]
    fn last_key_bytes(&self) -> StorageResult<Option<Vec<u8>>> {
        let mut key_val = mdbx_sys::MDBX_val {
            iov_len: 0,
            iov_base: std::ptr::null_mut(),
        };
        let mut data_val = mdbx_sys::MDBX_val {
            iov_len: 0,
            iov_base: std::ptr::null_mut(),
        };
        // SAFETY: `self.raw` is open on a live non-integerkey table for the active RW txn.
        let rc = unsafe {
            mdbx_sys::mdbx_cursor_get(self.raw, &mut key_val, &mut data_val, mdbx_sys::MDBX_LAST)
        };
        match rc {
            mdbx_sys::MDBX_SUCCESS => {
                let bytes = if key_val.iov_len == 0 {
                    &[]
                } else {
                    // SAFETY: `iov_base` points to `iov_len` readable bytes for the active RW txn.
                    unsafe {
                        std::slice::from_raw_parts(key_val.iov_base as *const u8, key_val.iov_len)
                    }
                };
                Ok(Some(bytes.to_vec()))
            }
            mdbx_sys::MDBX_NOTFOUND => Ok(None),
            other => Err(StorageError::backend(format!(
                "MDBX mdbx_cursor_get(MDBX_LAST) failed with rc={other}"
            ))),
        }
    }

    #[inline]
    fn put_with_flags(
        &self,
        key: &[u8],
        value: &[u8],
        flags: mdbx_sys::MDBX_put_flags_t,
    ) -> StorageResult<()> {
        let key_val = mdbx_sys::MDBX_val {
            iov_len: key.len(),
            iov_base: key.as_ptr() as *mut c_void,
        };
        let mut data_val = mdbx_sys::MDBX_val {
            iov_len: value.len(),
            iov_base: value.as_ptr() as *mut c_void,
        };
        // SAFETY: `self.raw` is open for the enclosing RW txn, and `key`/`value` remain borrowed for the call.
        let rc = unsafe { mdbx_sys::mdbx_cursor_put(self.raw, &key_val, &mut data_val, flags) };
        if rc != mdbx_sys::MDBX_SUCCESS {
            return Err(StorageError::backend(format!(
                "MDBX mdbx_cursor_put failed with rc={rc}"
            )));
        }
        Ok(())
    }

    /// Reserves page space in-place via `MDBX_RESERVE` (optionally combined with
    /// `MDBX_APPEND`) and writes `[tag, payload...]` directly into the dirty MDBX
    /// page, avoiding an intermediate `val_buf` copy on larger inline values.
    #[inline]
    fn put_reserve_tagged(
        &self,
        key: &[u8],
        tag: u8,
        payload: &[u8],
        append: bool,
    ) -> StorageResult<()> {
        let key_val = mdbx_sys::MDBX_val {
            iov_len: key.len(),
            iov_base: key.as_ptr() as *mut c_void,
        };
        let total_len = 1usize.saturating_add(payload.len());
        let mut data_val = mdbx_sys::MDBX_val {
            iov_len: total_len,
            iov_base: std::ptr::null_mut(),
        };
        let mut flags = mdbx_sys::MDBX_RESERVE as mdbx_sys::MDBX_put_flags_t;
        if append {
            flags |= mdbx_sys::MDBX_APPEND as mdbx_sys::MDBX_put_flags_t;
        }
        // SAFETY: `self.raw` is open for the enclosing RW txn. With `MDBX_RESERVE`,
        // libmdbx returns a writable page pointer of length `total_len` in `data_val.iov_base`.
        let rc = unsafe { mdbx_sys::mdbx_cursor_put(self.raw, &key_val, &mut data_val, flags) };
        if rc != mdbx_sys::MDBX_SUCCESS || data_val.iov_base.is_null() {
            return Err(StorageError::backend(format!(
                "MDBX mdbx_cursor_put(MDBX_RESERVE) failed with rc={rc}"
            )));
        }
        // SAFETY: `data_val.iov_base` is valid for `total_len` writable bytes until the next write op.
        unsafe {
            let dst = data_val.iov_base as *mut u8;
            *dst = tag;
            if !payload.is_empty() {
                std::ptr::copy_nonoverlapping(payload.as_ptr(), dst.add(1), payload.len());
            }
        }
        Ok(())
    }

    #[inline]
    fn put(&self, key: &[u8], value: &[u8]) -> StorageResult<()> {
        self.put_with_flags(
            key,
            value,
            mdbx_sys::MDBX_UPSERT as mdbx_sys::MDBX_put_flags_t,
        )
    }

    /// Rightmost-leaf append fast path; caller must prove `key` is strictly greater
    /// than the table's current maximum key.
    #[inline]
    fn put_append(&self, key: &[u8], value: &[u8]) -> StorageResult<()> {
        self.put_with_flags(
            key,
            value,
            mdbx_sys::MDBX_APPEND as mdbx_sys::MDBX_put_flags_t,
        )
    }
}

impl Drop for WriteCursor {
    #[inline]
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was opened by `mdbx_cursor_open` and is dropped before its txn commits/aborts.
            unsafe { mdbx_sys::mdbx_cursor_close(self.raw) };
        }
    }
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
    // SAFETY: `txn` is an active RW transaction on `dbi`, and `key`/`value` remain borrowed for the call.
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
    // SAFETY: `txn` is an active RW transaction on `dbi`, and `key` remains borrowed for the call.
    let rc = unsafe { mdbx_sys::mdbx_del(txn, dbi, &key_val, std::ptr::null()) };
    if rc != mdbx_sys::MDBX_SUCCESS && rc != mdbx_sys::MDBX_NOTFOUND {
        return Err(StorageError::backend(format!(
            "MDBX mdbx_del failed with rc={rc}"
        )));
    }
    Ok(())
}

/// Per-table rightmost-key latch enabling `MDBX_APPEND` on strictly ascending
/// tail inserts across all 5 v2 tables without risking `MDBX_KEYEXIST`/`MDBX_EKEYMISMATCH`.
enum TableAppendState {
    Disabled,
    Unknown,
    Empty,
    LastU32(u32),
    LastBytes(Vec<u8>),
}

/// Amortize order checks and a rightmost-page lookup over a bulk commit.
/// Small steady-state blocks should not probe tables whose cursors already
/// sort after almost every new key.
pub(super) const BULK_WRITE_ROWS: usize = 4096;

/// Minimum inline payload length at which `MDBX_RESERVE` avoids copying through `val_buf`.
const MDBX_RESERVE_MIN_INLINE_BYTES: usize = 128;

/// Writes a batch of sorted logical mutations across the 5 v2 data DBIs using
/// lazily opened per-table RW cursors with generalized `MDBX_APPEND` and `MDBX_RESERVE`.
fn write_mutations_to_tables(
    txn_raw: *mut mdbx_sys::MDBX_txn,
    tables: MdbxTables,
    mutations: &[(&[u8], Option<&[u8]>)],
    cold_indices: &[usize],
    cold_refs: &[StaticFileRef],
    val_buf: &mut Vec<u8>,
) -> StorageResult<()> {
    let mut cursors: [Option<WriteCursor>; 5] = [None, None, None, None, None];
    let mut append_states = std::array::from_fn(|_| TableAppendState::Unknown);
    if mutations.len() < BULK_WRITE_ROWS {
        for table in [DataTable::State, DataTable::Ledger, DataTable::Mpt] {
            append_states[table as usize] = TableAppendState::Disabled;
        }
    }
    let mut key_scratch = AlignedU32Key::default();
    let mut next_cold_pos = 0usize;

    for (idx, (key, value)) in mutations.iter().enumerate() {
        let table = classify_data_key(key);
        let dbi = tables.dbi(table);
        let phys_key = encode_physical_key(table, key, &mut key_scratch);
        let is_cold = next_cold_pos < cold_indices.len() && cold_indices[next_cold_pos] == idx;
        match value {
            Some(_) if is_cold => {
                let ptr = cold_refs[next_cold_pos];
                next_cold_pos += 1;
                let encoded_ptr = ptr.encode();
                let mut buf = [0u8; 1 + StaticFileRef::ENCODED_SIZE];
                buf[0] = TAG_STATIC_REF;
                buf[1..].copy_from_slice(&encoded_ptr);
                put_table_entry(
                    txn_raw,
                    &mut cursors,
                    &mut append_states,
                    table,
                    dbi,
                    phys_key,
                    &buf,
                )?;
            }
            Some(val) if val.len() >= MDBX_RESERVE_MIN_INLINE_BYTES => {
                put_table_entry_reserve_tagged(
                    txn_raw,
                    &mut cursors,
                    &mut append_states,
                    table,
                    dbi,
                    phys_key,
                    TAG_INLINE,
                    val,
                )?;
            }
            Some(val) => {
                val_buf.clear();
                val_buf.reserve(1 + val.len());
                val_buf.push(TAG_INLINE);
                val_buf.extend_from_slice(val);
                put_table_entry(
                    txn_raw,
                    &mut cursors,
                    &mut append_states,
                    table,
                    dbi,
                    phys_key,
                    val_buf,
                )?;
            }
            None => {
                del_raw_with_dbi(txn_raw, dbi, phys_key)?;
                // Deleting may lower the table maximum; re-query lazily before appending again.
                let state = &mut append_states[table as usize];
                if !matches!(state, TableAppendState::Disabled) {
                    *state = TableAppendState::Unknown;
                }
            }
        }
    }
    Ok(())
}

#[inline]
fn resolve_cursor_and_append<'a>(
    txn_raw: *mut mdbx_sys::MDBX_txn,
    cursors: &'a mut [Option<WriteCursor>; 5],
    append_states: &mut [TableAppendState; 5],
    table: DataTable,
    dbi: mdbx_sys::MDBX_dbi,
    phys_key: &[u8],
) -> StorageResult<(&'a WriteCursor, bool)> {
    let tidx = table as usize;
    let slot = &mut cursors[tidx];
    if slot.is_none() {
        *slot = Some(WriteCursor::open(txn_raw, dbi)?);
    }
    let Some(cursor) = slot.as_ref() else {
        return Err(StorageError::backend(
            "MDBX write cursor was not initialized",
        ));
    };

    if table == DataTable::LedgerHashIdx {
        let h = u32::from_ne_bytes([phys_key[0], phys_key[1], phys_key[2], phys_key[3]]);
        if matches!(append_states[tidx], TableAppendState::Unknown) {
            append_states[tidx] = match cursor.last_u32_key()? {
                Some(prev) => TableAppendState::LastU32(prev),
                None => TableAppendState::Empty,
            };
        }
        let can_append = match append_states[tidx] {
            TableAppendState::Empty => true,
            TableAppendState::LastU32(prev) => h > prev,
            _ => false,
        };
        if can_append {
            append_states[tidx] = TableAppendState::LastU32(h);
        }
        return Ok((cursor, can_append));
    }

    // A cleared store can receive millions of ordered state and ledger
    // keys before the new tip is published. Probe the actual right edge in
    // this write transaction, never infer emptiness from the import mode.
    if matches!(append_states[tidx], TableAppendState::Disabled) {
        return Ok((cursor, false));
    }

    if matches!(append_states[tidx], TableAppendState::Unknown) {
        append_states[tidx] = match cursor.last_key_bytes()? {
            Some(prev) => TableAppendState::LastBytes(prev),
            None => TableAppendState::Empty,
        };
    }
    let can_append = match &mut append_states[tidx] {
        TableAppendState::Empty => {
            append_states[tidx] = TableAppendState::LastBytes(phys_key.to_vec());
            true
        }
        TableAppendState::LastBytes(prev) if phys_key > prev.as_slice() => {
            prev.clear();
            prev.extend_from_slice(phys_key);
            true
        }
        _ => false,
    };
    Ok((cursor, can_append))
}

#[inline]
fn put_table_entry(
    txn_raw: *mut mdbx_sys::MDBX_txn,
    cursors: &mut [Option<WriteCursor>; 5],
    append_states: &mut [TableAppendState; 5],
    table: DataTable,
    dbi: mdbx_sys::MDBX_dbi,
    phys_key: &[u8],
    encoded_val: &[u8],
) -> StorageResult<()> {
    let (cursor, can_append) =
        resolve_cursor_and_append(txn_raw, cursors, append_states, table, dbi, phys_key)?;
    if can_append {
        cursor.put_append(phys_key, encoded_val)
    } else {
        cursor.put(phys_key, encoded_val)
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn put_table_entry_reserve_tagged(
    txn_raw: *mut mdbx_sys::MDBX_txn,
    cursors: &mut [Option<WriteCursor>; 5],
    append_states: &mut [TableAppendState; 5],
    table: DataTable,
    dbi: mdbx_sys::MDBX_dbi,
    phys_key: &[u8],
    tag: u8,
    payload: &[u8],
) -> StorageResult<()> {
    let (cursor, can_append) =
        resolve_cursor_and_append(txn_raw, cursors, append_states, table, dbi, phys_key)?;
    cursor.put_reserve_tagged(phys_key, tag, payload, can_append)
}

/// Direct zero-copy point lookup routed to the owning v2 `MDBX_dbi`.
#[inline]
pub(crate) fn with_logical_with_tables<R>(
    txn: *mut mdbx_sys::MDBX_txn,
    tables: MdbxTables,
    logical_key: &[u8],
    static_files: &StaticFileStore,
    f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    let table = classify_data_key(logical_key);
    let mut key_scratch = AlignedU32Key::default();
    let phys_key = encode_physical_key(table, logical_key, &mut key_scratch);
    with_raw_with_dbi(txn, tables.dbi(table), phys_key, static_files, f)
}

/// Direct point lookup routed to the owning v2 `MDBX_dbi`.
#[inline]
pub(crate) fn get_logical_with_tables(
    txn: *mut mdbx_sys::MDBX_txn,
    tables: MdbxTables,
    logical_key: &[u8],
    static_files: &StaticFileStore,
) -> Option<Vec<u8>> {
    with_logical_with_tables(txn, tables, logical_key, static_files, <[u8]>::to_vec)
}

#[inline]
pub(super) fn contains_logical_with_tables(
    txn: *mut mdbx_sys::MDBX_txn,
    tables: MdbxTables,
    logical_key: &[u8],
    static_files: &StaticFileStore,
) -> bool {
    let table = classify_data_key(logical_key);
    let mut key_scratch = AlignedU32Key::default();
    let phys_key = encode_physical_key(table, logical_key, &mut key_scratch);
    contains_raw_with_dbi(txn, tables.dbi(table), phys_key, static_files)
}

/// Direct zero-copy point lookup via cached `MDBX_dbi` bypassing `open_table` / `CString`.
#[inline]
pub(crate) fn with_raw_with_dbi<R>(
    txn: *mut mdbx_sys::MDBX_txn,
    dbi: mdbx_sys::MDBX_dbi,
    key: &[u8],
    static_files: &StaticFileStore,
    f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    let key_val = mdbx_sys::MDBX_val {
        iov_len: key.len(),
        iov_base: key.as_ptr() as *mut c_void,
    };
    let mut data_val = mdbx_sys::MDBX_val {
        iov_len: 0,
        iov_base: std::ptr::null_mut(),
    };
    // SAFETY: `txn` is an active transaction on `dbi`, and `key_val`/`data_val` stay valid for the call.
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
            match with_decoded_tagged_value(slice, static_files, f) {
                Ok(val) => Some(val),
                Err(StorageError::KeyNotFound { .. }) => {
                    tracing::debug!(
                        target: "neo::storage",
                        "MDBX cold segment entry is absent (pruned segment); returning None"
                    );
                    None
                }
                Err(err) => {
                    panic!("fatal MDBX tagged value corruption during point lookup: {err}");
                }
            }
        }
        mdbx_sys::MDBX_NOTFOUND => None,
        other => {
            panic!("fatal MDBX mdbx_get error (rc={other}) during point lookup");
        }
    }
}

#[inline]
fn contains_raw_with_dbi(
    txn: *mut mdbx_sys::MDBX_txn,
    dbi: mdbx_sys::MDBX_dbi,
    key: &[u8],
    static_files: &StaticFileStore,
) -> bool {
    let key_val = mdbx_sys::MDBX_val {
        iov_len: key.len(),
        iov_base: key.as_ptr() as *mut c_void,
    };
    let mut data_val = mdbx_sys::MDBX_val {
        iov_len: 0,
        iov_base: std::ptr::null_mut(),
    };
    // SAFETY: `txn` is an active transaction on `dbi`, and `key_val`/`data_val` stay valid for the call.
    let rc = unsafe { mdbx_sys::mdbx_get(txn, dbi, &key_val, &mut data_val) };
    match rc {
        mdbx_sys::MDBX_SUCCESS => {
            if data_val.iov_len == 1 + StaticFileRef::ENCODED_SIZE {
                // SAFETY: `mdbx_get` returned `MDBX_SUCCESS` with `iov_len` readable bytes
                // valid for the lifetime of `txn`.
                let slice = unsafe {
                    std::slice::from_raw_parts(data_val.iov_base as *const u8, data_val.iov_len)
                };
                if slice[0] == TAG_STATIC_REF
                    && let Some(ptr) = StaticFileRef::decode(&slice[1..])
                {
                    return ptr.segment_id >= static_files.pruned_floor();
                }
            }
            true
        }
        mdbx_sys::MDBX_NOTFOUND => false,
        other => {
            panic!("fatal MDBX mdbx_get(contains) error (rc={other})");
        }
    }
}

/// Reusable zero-copy RO B+Tree cursor over a cached `MDBX_dbi`, lifetime-bound
/// to its enclosing RO transaction to prevent outliving the transaction.
pub(crate) struct ReadCursor<'txn> {
    raw: *mut mdbx_sys::MDBX_cursor,
    _txn: std::marker::PhantomData<&'txn ()>,
}

impl<'txn> ReadCursor<'txn> {
    #[inline]
    pub(crate) fn open(
        txn: &'txn Transaction<'_, RO, MdbxMapMode>,
        dbi: mdbx_sys::MDBX_dbi,
    ) -> Self {
        Self::try_open(txn, dbi).expect("fatal MDBX mdbx_cursor_open(RO) error during range scan")
    }

    #[inline]
    pub(crate) fn try_open(
        txn: &'txn Transaction<'_, RO, MdbxMapMode>,
        dbi: mdbx_sys::MDBX_dbi,
    ) -> Option<Self> {
        let mut cursor: *mut mdbx_sys::MDBX_cursor = std::ptr::null_mut();
        // SAFETY: `txn` is an active RO transaction on live `dbi`.
        let rc = unsafe { mdbx_sys::mdbx_cursor_open(txn.txn().0, dbi, &mut cursor) };
        if rc != mdbx_sys::MDBX_SUCCESS || cursor.is_null() {
            tracing::error!(
                target: "neo::storage",
                rc,
                "MDBX mdbx_cursor_open(RO) failed"
            );
            return None;
        }
        Some(Self {
            raw: cursor,
            _txn: std::marker::PhantomData,
        })
    }

    #[inline]
    fn get_op(
        &mut self,
        mut key_val: mdbx_sys::MDBX_val,
        op: mdbx_sys::MDBX_cursor_op,
    ) -> Option<(&[u8], &[u8])> {
        if self.raw.is_null() {
            return None;
        }
        let mut data_val = mdbx_sys::MDBX_val {
            iov_len: 0,
            iov_base: std::ptr::null_mut(),
        };
        // SAFETY: `self.raw` is open for the enclosing RO txn; returned slices
        // point to immutable mmap pages valid until this cursor advances or drops.
        let rc = unsafe { mdbx_sys::mdbx_cursor_get(self.raw, &mut key_val, &mut data_val, op) };
        match rc {
            // SAFETY: `mdbx_cursor_get` succeeded, so `key_val` and `data_val`
            // point to valid immutable mmap bytes for the enclosing RO txn.
            mdbx_sys::MDBX_SUCCESS => unsafe {
                let k = if key_val.iov_len == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(key_val.iov_base as *const u8, key_val.iov_len)
                };
                let v = if data_val.iov_len == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(data_val.iov_base as *const u8, data_val.iov_len)
                };
                Some((k, v))
            },
            mdbx_sys::MDBX_NOTFOUND => None,
            other => {
                panic!("fatal MDBX mdbx_cursor_get error (rc={other}) during scan");
            }
        }
    }

    #[inline]
    pub(crate) fn first(&mut self) -> Option<(&[u8], &[u8])> {
        self.get_op(
            mdbx_sys::MDBX_val {
                iov_len: 0,
                iov_base: std::ptr::null_mut(),
            },
            mdbx_sys::MDBX_FIRST,
        )
    }

    #[inline]
    pub(crate) fn last(&mut self) -> Option<(&[u8], &[u8])> {
        self.get_op(
            mdbx_sys::MDBX_val {
                iov_len: 0,
                iov_base: std::ptr::null_mut(),
            },
            mdbx_sys::MDBX_LAST,
        )
    }

    #[inline]
    pub(crate) fn next(&mut self) -> Option<(&[u8], &[u8])> {
        self.get_op(
            mdbx_sys::MDBX_val {
                iov_len: 0,
                iov_base: std::ptr::null_mut(),
            },
            mdbx_sys::MDBX_NEXT,
        )
    }

    #[inline]
    pub(crate) fn prev(&mut self) -> Option<(&[u8], &[u8])> {
        self.get_op(
            mdbx_sys::MDBX_val {
                iov_len: 0,
                iov_base: std::ptr::null_mut(),
            },
            mdbx_sys::MDBX_PREV,
        )
    }

    #[inline]
    pub(crate) fn set_range(&mut self, key: &[u8]) -> Option<(&[u8], &[u8])> {
        self.get_op(
            mdbx_sys::MDBX_val {
                iov_len: key.len(),
                iov_base: key.as_ptr() as *mut c_void,
            },
            mdbx_sys::MDBX_SET_RANGE,
        )
    }
}

impl Drop for ReadCursor<'_> {
    #[inline]
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was opened by `mdbx_cursor_open` and closes before its txn ends.
            unsafe { mdbx_sys::mdbx_cursor_close(self.raw) };
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScanRange<'a> {
    pub(super) prefix: Option<&'a [u8]>,
    pub(super) upper_exclusive: Option<&'a [u8]>,
    pub(super) direction: SeekDirection,
    pub(super) cursor: Option<&'a [u8]>,
}

fn seek_table_chunk(
    txn: &Transaction<'_, RO, MdbxMapMode>,
    table: DataTable,
    dbi: mdbx_sys::MDBX_dbi,
    static_files: &StaticFileStore,
    range: ScanRange<'_>,
    limit: usize,
    keep: impl Fn(&[u8]) -> bool,
) -> (RawScanRows, bool) {
    let ScanRange {
        prefix,
        upper_exclusive,
        direction,
        cursor: excl_cursor_key,
    } = range;
    if limit == 0 {
        return (Vec::new(), true);
    }
    let prefix = prefix.filter(|p| !p.is_empty());
    let mut cursor = ReadCursor::open(txn, dbi);
    let mut rows = Vec::with_capacity(limit.min(64));
    let mut exhausted = false;

    match direction {
        SeekDirection::Forward => {
            if let (Some(p), Some(s)) = (prefix, excl_cursor_key)
                && prefix_successor(p).is_some_and(|u| s >= u.as_slice())
            {
                return (Vec::new(), true);
            }
            let seek_logical = match (prefix, excl_cursor_key) {
                (Some(p), Some(s)) if s > p => Some(s),
                (Some(p), _) => Some(p),
                (None, Some(s)) => Some(s),
                (None, None) => None,
            };
            let mut item = if table == DataTable::LedgerHashIdx {
                match seek_logical {
                    Some(b) => match hash_idx_lower_inclusive(b) {
                        Some(h) => {
                            let aligned_key = AlignedU32Key::from_u32_ne(h);
                            cursor.set_range(aligned_key.as_bytes())
                        }
                        None => return (Vec::new(), true),
                    },
                    None => cursor.first(),
                }
            } else {
                match seek_logical {
                    Some(b) => cursor.set_range(b),
                    None => cursor.first(),
                }
            };

            while let Some((phys_k, tagged)) = item {
                let mut skip = false;
                let mut stop = false;
                let mut match_vec = None;
                with_logical_key(table, phys_k, |k| {
                    if let Some(s) = excl_cursor_key
                        && k <= s
                    {
                        skip = true;
                        return;
                    }
                    if let Some(p) = prefix
                        && !k.starts_with(p)
                    {
                        stop = true;
                        return;
                    }
                    if let Some(u) = upper_exclusive
                        && k >= u
                    {
                        stop = true;
                        return;
                    }
                    match_vec = Some(k.to_vec());
                });
                if stop {
                    exhausted = true;
                    break;
                }
                if skip {
                    item = cursor.next();
                    continue;
                }
                let v = match decode_tagged_value(tagged, static_files) {
                    Ok(v) => v,
                    Err(StorageError::KeyNotFound { .. }) => {
                        tracing::debug!(
                            target: "neo::storage",
                            "skipping MDBX entry pointing to pruned cold segment"
                        );
                        item = cursor.next();
                        continue;
                    }
                    Err(err) => {
                        panic!("fatal MDBX entry corruption during forward scan: {err}");
                    }
                };
                if let Some(key) = match_vec {
                    rows.push((key, v));
                }
                if rows.len() == limit {
                    break;
                }
                item = cursor.next();
            }
            if rows.len() < limit {
                exhausted = true;
            }
        }
        SeekDirection::Backward => {
            if let (Some(p), Some(s)) = (prefix, excl_cursor_key)
                && s <= p
            {
                return (Vec::new(), true);
            }
            let prefix_upper = prefix.and_then(prefix_successor);
            let effective_upper: Option<&[u8]> =
                match (prefix_upper.as_deref(), upper_exclusive, excl_cursor_key) {
                    (Some(a), Some(b), Some(c)) => Some(a.min(b).min(c)),
                    (Some(a), Some(b), None) => Some(a.min(b)),
                    (Some(a), None, Some(c)) => Some(a.min(c)),
                    (None, Some(b), Some(c)) => Some(b.min(c)),
                    (Some(a), None, None) => Some(a),
                    (None, Some(b), None) => Some(b),
                    (None, None, Some(c)) => Some(c),
                    (None, None, None) => None,
                };
            let mut item = if table == DataTable::LedgerHashIdx {
                match effective_upper {
                    Some(u) => match hash_idx_upper_exclusive(u) {
                        None => return (Vec::new(), true),
                        Some(None) => cursor.last(),
                        Some(Some(uh)) => {
                            let aligned_key = AlignedU32Key::from_u32_ne(uh);
                            if cursor.set_range(aligned_key.as_bytes()).is_some() {
                                cursor.prev()
                            } else {
                                cursor.last()
                            }
                        }
                    },
                    None => cursor.last(),
                }
            } else {
                match effective_upper {
                    Some(u) => {
                        if cursor.set_range(u).is_some() {
                            cursor.prev()
                        } else {
                            cursor.last()
                        }
                    }
                    None => cursor.last(),
                }
            };

            while let Some((phys_k, tagged)) = item {
                let mut skip = false;
                let mut stop = false;
                let mut match_vec = None;
                with_logical_key(table, phys_k, |k| {
                    if let Some(s) = excl_cursor_key
                        && k >= s
                    {
                        skip = true;
                        return;
                    }
                    if let Some(u) = upper_exclusive
                        && k >= u
                    {
                        skip = true;
                        return;
                    }
                    if let Some(p) = prefix
                        && !k.starts_with(p)
                    {
                        stop = true;
                        return;
                    }
                    match_vec = Some(k.to_vec());
                });
                if stop {
                    exhausted = true;
                    break;
                }
                if skip {
                    item = cursor.prev();
                    continue;
                }
                let value = if match_vec.as_deref().is_some_and(&keep) {
                    decode_tagged_value(tagged, static_files)
                } else {
                    Ok(Vec::new())
                };
                let v = match value {
                    Ok(v) => v,
                    Err(StorageError::KeyNotFound { .. }) => {
                        tracing::debug!(
                            target: "neo::storage",
                            "skipping MDBX entry pointing to pruned cold segment"
                        );
                        item = cursor.prev();
                        continue;
                    }
                    Err(err) => {
                        panic!("fatal MDBX entry corruption during backward scan: {err}");
                    }
                };
                if let Some(key) = match_vec {
                    rows.push((key, v));
                }
                if rows.len() == limit {
                    break;
                }
                item = cursor.prev();
            }
            if rows.len() < limit {
                exhausted = true;
            }
        }
    }

    (rows, exhausted)
}

pub(crate) fn seek_limited_from_ro_txn(
    txn: &Transaction<'_, RO, MdbxMapMode>,
    tables: MdbxTables,
    static_files: &StaticFileStore,
    key_prefix: Option<&[u8]>,
    start: Option<&[u8]>,
    direction: SeekDirection,
    limit: usize,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    if limit == 0 {
        return Vec::new();
    }
    let (rows, _) = fetch_range_chunk(
        txn,
        tables,
        static_files,
        key_prefix,
        None,
        direction,
        start,
        limit,
    );
    rows
}

/// Fetches up to `chunk_limit` `(logical_key, decoded_value)` pairs across the
/// minimal matching subset of v2 `MDBX` tables, returning `(rows, exhausted)`.
pub(crate) fn fetch_range_chunk(
    tx: &Transaction<'_, RO, MdbxMapMode>,
    tables: MdbxTables,
    static_files: &StaticFileStore,
    prefix: Option<&[u8]>,
    upper_exclusive: Option<&[u8]>,
    direction: SeekDirection,
    last_yielded_key: Option<&[u8]>,
    chunk_limit: usize,
) -> (RawScanRows, bool) {
    let range = ScanRange {
        prefix,
        upper_exclusive,
        direction,
        cursor: last_yielded_key,
    };
    fetch_range_chunk_inner(tx, tables, static_files, range, chunk_limit, |_| true)
}

// Keep rejected keys through the multi-table merge so they still count
// toward the page limit. The filtered reader discards them before returning.
pub(super) fn fetch_range_chunk_inner(
    tx: &Transaction<'_, RO, MdbxMapMode>,
    tables: MdbxTables,
    static_files: &StaticFileStore,
    range: ScanRange<'_>,
    chunk_limit: usize,
    keep: impl Fn(&[u8]) -> bool + Copy,
) -> (RawScanRows, bool) {
    if chunk_limit == 0 {
        return (Vec::new(), true);
    }
    let ScanRange {
        prefix, direction, ..
    } = range;
    let selected = tables_for_prefix(prefix);
    let slice = selected.as_slice();
    if slice.len() == 1 {
        let table = slice[0];
        return seek_table_chunk(
            tx,
            table,
            tables.dbi(table),
            static_files,
            range,
            chunk_limit,
            keep,
        );
    }

    let mut merged = Vec::new();
    let mut all_exhausted = true;
    for &table in slice {
        let (mut part, part_exhausted) = seek_table_chunk(
            tx,
            table,
            tables.dbi(table),
            static_files,
            range,
            chunk_limit,
            keep,
        );
        if !part_exhausted {
            all_exhausted = false;
        }
        merged.append(&mut part);
    }
    match direction {
        SeekDirection::Forward => merged.sort_by(|a, b| a.0.cmp(&b.0)),
        SeekDirection::Backward => merged.sort_by(|a, b| b.0.cmp(&a.0)),
    }
    let truncated = merged.len() > chunk_limit;
    if truncated {
        merged.truncate(chunk_limit);
    }
    (merged, all_exhausted && !truncated)
}

/// Lazy chunked cursor iterator over short-lived `MDBX` read-only transactions.
///
/// Opens an `RO` transaction only per chunk refill and drops it immediately so
/// unexhausted iterators never pin `max_readers` slots or MVCC pages.
pub(crate) struct MdbxRangeIter {
    db: Arc<Database<MdbxMapMode>>,
    tables: MdbxTables,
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
        db: Arc<Database<MdbxMapMode>>,
        tables: MdbxTables,
        static_files: Arc<StaticFileStore>,
        prefix: Option<&[u8]>,
        upper_exclusive: Option<&[u8]>,
        direction: SeekDirection,
    ) -> Self {
        Self {
            db,
            tables,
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
            self.tables,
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
