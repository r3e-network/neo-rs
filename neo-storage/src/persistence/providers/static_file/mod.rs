//! Segmented append-only flat file storage for immutable cold Neo N3 payloads.
//!
//! [`StaticFileStore`] forms the cold tier of the hybrid storage architecture:
//! - Immutable Ledger blocks/transactions and large contract/MPT payloads are
//!   appended sequentially in framed records `[len: u32 LE][xxh3_64: u64 LE][payload]`.
//! - Completed segments are memory-mapped read-only via [`memmap2::Mmap`] for
//!   zero-copy O(1) slice access.
//! - The currently active writable segment is read via lock-free positional OS
//!   reads (`seek_read` on Windows, `read_at` on Unix) so Windows never faces
//!   `STATUS_USER_MAPPED_FILE` conflicts when appending or truncating.

#![allow(unsafe_code)]
//! - Crash recovery is guaranteed because the authoritative `(segment_id, offset)`
//!   write head is committed atomically inside the hot `MDBX` metadata table; any
//!   uncommitted trailing bytes left by a crash are truncated away on reopen before
//!   any memory maps are created.

use crate::error::{StorageError, StorageResult};
use memmap2::{Mmap, MmapOptions};
use neo_primitives::codec::compression::{CompressionAlgorithm, compress_zstd_level, decompress};
use parking_lot::{Mutex, RwLock};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use xxhash_rust::xxh3::xxh3_64;

pub mod flat_history;
pub use flat_history::{
    FlatHistoryRecord, FlatHistoryStore, decode_flat_history_record, encode_flat_history_record,
};

/// Durable metadata filename recording the lowest retained sealed segment ID
/// after sliding-window pruning (`[min_segment_id: u32 LE]`).
const PRUNED_FLOOR_FILE: &str = "seg_floor.meta";

/// Durable metadata filename recording per-segment inclusive maximum block height
/// as repeated `[segment_id: u32 LE][max_height: u32 LE]` pairs.
const SEGMENT_HEIGHTS_FILE: &str = "seg_heights.meta";

/// Size in bytes of the fixed record header `[len: u32 LE][checksum: u64 LE]`.
const RECORD_HEADER_SIZE: usize = 12;

/// Maximum permitted byte length of a single static record payload (64 MiB).
const MAX_STATIC_RECORD_BYTES: usize = 64 * 1024 * 1024;

/// Bit 31 of [`StaticFileRef::len`] / on-disk frame header length marks a
/// Zstd-compressed payload. Uncompressed legacy frames keep bit 31 clear
/// (since `MAX_STATIC_RECORD_BYTES` is 64 MiB, well below `2^31`).
const STATIC_LEN_ZSTD_FLAG: u32 = 1 << 31;
const STATIC_LEN_MASK: u32 = !STATIC_LEN_ZSTD_FLAG;
const STATIC_ZSTD_MIN_BYTES: usize = 256;
const STATIC_ZSTD_MIN_SAVINGS: usize = 16;

fn prepare_static_payload<'a>(raw: &'a [u8]) -> (Cow<'a, [u8]>, u32) {
    if raw.len() >= STATIC_ZSTD_MIN_BYTES
        && let Ok(compressed) = compress_zstd_level(raw, 1)
        && compressed.len().saturating_add(STATIC_ZSTD_MIN_SAVINGS) <= raw.len()
        && compressed.len() <= MAX_STATIC_RECORD_BYTES
    {
        let tagged_len = (compressed.len() as u32) | STATIC_LEN_ZSTD_FLAG;
        return (Cow::Owned(compressed), tagged_len);
    }
    (Cow::Borrowed(raw), raw.len() as u32)
}

fn deliver_static_payload<R>(
    stored: &[u8],
    is_zstd: bool,
    f: impl FnOnce(&[u8]) -> R,
) -> StorageResult<R> {
    if !is_zstd {
        return Ok(f(stored));
    }
    let decoded =
        decompress(stored, CompressionAlgorithm::Zstd, MAX_STATIC_RECORD_BYTES).map_err(|err| {
            StorageError::serialization(format!("static record zstd decode failed: {err}"))
        })?;
    Ok(f(&decoded))
}

/// Default maximum size of a single cold segment file before rollover (32 MiB).
pub const DEFAULT_SEGMENT_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Byte pointer locating one payload record inside [`StaticFileStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StaticFileRef {
    /// Zero-based segment file index (`seg_<segment_id>.dat`).
    pub segment_id: u32,
    /// Byte offset of the 12-byte record header inside that segment file.
    pub offset: u64,
    /// Uncompressed payload byte length (excluding the 12-byte header).
    pub len: u32,
}

impl StaticFileRef {
    /// Serialized byte length of a [`StaticFileRef`].
    pub const ENCODED_SIZE: usize = 16;

    /// On-disk payload byte length (masking out compression flag bits).
    #[must_use]
    pub const fn stored_byte_len(self) -> u32 {
        self.len & STATIC_LEN_MASK
    }

    /// Returns `true` when this static record payload is Zstd-compressed.
    #[must_use]
    pub const fn is_zstd(self) -> bool {
        (self.len & STATIC_LEN_ZSTD_FLAG) != 0
    }

    /// Encodes the pointer into a 16-byte little-endian array.
    #[must_use]
    pub const fn encode(self) -> [u8; Self::ENCODED_SIZE] {
        let seg = self.segment_id.to_le_bytes();
        let off = self.offset.to_le_bytes();
        let len = self.len.to_le_bytes();
        [
            seg[0], seg[1], seg[2], seg[3], off[0], off[1], off[2], off[3], off[4], off[5], off[6],
            off[7], len[0], len[1], len[2], len[3],
        ]
    }

    /// Decodes a pointer from a 16-byte little-endian slice.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::ENCODED_SIZE {
            return None;
        }
        let segment_id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let offset = u64::from_le_bytes([
            bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
        ]);
        let len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        Some(Self {
            segment_id,
            offset,
            len,
        })
    }
}

/// Authoritative committed append cursor stored in `MDBX`'s metadata table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StaticFileHead {
    /// Active segment index at the committed tail.
    pub segment_id: u32,
    /// Valid committed byte length inside `segment_id`.
    pub offset: u64,
}

impl StaticFileHead {
    /// Serialized byte length of a [`StaticFileHead`].
    pub const ENCODED_SIZE: usize = 12;

    /// Encodes the head cursor into a 12-byte little-endian array.
    #[must_use]
    pub const fn encode(self) -> [u8; Self::ENCODED_SIZE] {
        let seg = self.segment_id.to_le_bytes();
        let off = self.offset.to_le_bytes();
        [
            seg[0], seg[1], seg[2], seg[3], off[0], off[1], off[2], off[3], off[4], off[5], off[6],
            off[7],
        ]
    }

    /// Decodes the head cursor from a 12-byte little-endian slice.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::ENCODED_SIZE {
            return None;
        }
        let segment_id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let offset = u64::from_le_bytes([
            bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
        ]);
        Some(Self { segment_id, offset })
    }
}

/// Configuration for [`StaticFileStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticFileConfig {
    /// Target maximum byte size per cold segment file before rolling to the next segment.
    pub segment_max_bytes: u64,
    /// Verifies `xxh3_64` payload checksums on every cold read.
    pub verify_checksums_on_read: bool,
}

impl Default for StaticFileConfig {
    fn default() -> Self {
        Self {
            segment_max_bytes: DEFAULT_SEGMENT_MAX_BYTES,
            verify_checksums_on_read: true,
        }
    }
}

#[derive(Debug)]
struct ActiveSegmentState {
    segment_id: u32,
    offset: u64,
    write_file: Option<File>,
    scratch: Vec<u8>,
    /// Rolled-over segments awaiting outer MDBX commit before being published to `sealed_mmaps`.
    pending_sealed_segments: Vec<u32>,
    /// Rolled-over segments closed while `durable == false` that still need `sync_data()`.
    unsynced_sealed_segments: Vec<u32>,
    /// True when a newly created segment file still needs parent-directory sync on Unix.
    dir_dirty: bool,
}

/// Segmented append-only cold payload store backed by immutable `mmap` segments
/// and lock-free positional reads on the active tail segment.
pub struct StaticFileStore {
    dir: PathBuf,
    config: StaticFileConfig,
    read_only: bool,
    /// Lowest retained segment ID (segments `< pruned_floor` have been pruned).
    pruned_floor: AtomicU32,
    /// Sealed immutable segments (`0..active_segment_id`), indexed by `segment_id`.
    /// Entries below `pruned_floor` are `None` so handles are dropped before unlink.
    sealed_mmaps: RwLock<Vec<Option<Arc<Mmap>>>>,
    /// Open read-only file handles indexed by `segment_id` for tail/active fallback reads.
    read_files: RwLock<Vec<Option<Arc<File>>>>,
    /// In-memory mirror `(segment_id, raw_bytes)` of the active segment for zero-syscall reads.
    active_segment_cache: RwLock<(u32, Vec<u8>)>,
    /// Durable map of `segment_id -> inclusive max block height` used by height-gated pruning.
    segment_max_heights: RwLock<BTreeMap<u32, u32>>,
    /// Blocks segment pruning while one or more checkpoints are copying cold segments.
    /// Checkpoints hold a read guard (concurrent checkpoints allowed); pruning uses `try_write`.
    prune_gate: RwLock<()>,
    /// Active checkpoint head pins preventing rollback below an in-flight checkpoint's head.
    pinned_heads: Mutex<Vec<(u64, StaticFileHead)>>,
    next_pin_id: AtomicU64,
    writer: Mutex<ActiveSegmentState>,
}

/// RAII guard pinning a committed [`StaticFileHead`] for the lifetime of an
/// online checkpoint so neither pruning nor rollback can invalidate segments
/// referenced by the checkpoint's MDBX snapshot.
pub struct StaticFileCheckpointPin<'a> {
    store: &'a StaticFileStore,
    pin_id: u64,
    _prune_guard: parking_lot::RwLockReadGuard<'a, ()>,
}

impl std::fmt::Debug for StaticFileCheckpointPin<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticFileCheckpointPin")
            .field("pin_id", &self.pin_id)
            .finish_non_exhaustive()
    }
}

impl Drop for StaticFileCheckpointPin<'_> {
    fn drop(&mut self) {
        self.store
            .pinned_heads
            .lock()
            .retain(|(id, _)| *id != self.pin_id);
    }
}

impl std::fmt::Debug for StaticFileStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sealed_count = self.sealed_mmaps.read().len();
        let head = self
            .writer
            .try_lock()
            .map(|guard| (guard.segment_id, guard.offset));
        f.debug_struct("StaticFileStore")
            .field("dir", &self.dir)
            .field("config", &self.config)
            .field("read_only", &self.read_only)
            .field("sealed_segments", &sealed_count)
            .field("head", &head)
            .finish_non_exhaustive()
    }
}

impl StaticFileStore {
    /// Opens or creates a [`StaticFileStore`] in `dir`, reconciling on-disk
    /// segment files with `committed_head` before creating any memory maps.
    pub fn open(
        dir: &Path,
        committed_head: StaticFileHead,
        config: StaticFileConfig,
        read_only: bool,
    ) -> StorageResult<Self> {
        if config.segment_max_bytes == 0 {
            return Err(StorageError::invalid_operation(
                "StaticFileConfig::segment_max_bytes must be non-zero",
            ));
        }

        if !read_only {
            fs::create_dir_all(dir).map_err(|err| {
                StorageError::io(format!(
                    "failed to create static file directory {}: {err}",
                    dir.display()
                ))
            })?;
        } else if !dir.exists() && (committed_head.segment_id > 0 || committed_head.offset > 0) {
            return Err(StorageError::backend(format!(
                "static file directory missing for committed head: {}",
                dir.display()
            )));
        }

        let pruned_floor = if dir.exists() {
            read_pruned_floor(dir)?
        } else {
            0
        };
        let mut segment_max_heights = if dir.exists() {
            read_segment_heights(dir)?
        } else {
            BTreeMap::new()
        };
        let heights_before = segment_max_heights.len();
        segment_max_heights
            .retain(|&seg_id, _| seg_id >= pruned_floor && seg_id < committed_head.segment_id);
        if segment_max_heights.len() != heights_before && !read_only {
            write_segment_heights(dir, &segment_max_heights)?;
        }
        if pruned_floor > committed_head.segment_id {
            return Err(StorageError::backend(format!(
                "static file pruned floor {pruned_floor} exceeds committed head segment {}",
                committed_head.segment_id
            )));
        }

        if !read_only {
            recover_segments(dir, committed_head, pruned_floor)?;
        }

        let mut sealed_mmaps = Vec::with_capacity(committed_head.segment_id as usize);
        let mut read_files = Vec::with_capacity(committed_head.segment_id as usize + 1);

        if dir.exists() {
            for seg_id in 0..committed_head.segment_id {
                if seg_id < pruned_floor {
                    sealed_mmaps.push(None);
                    read_files.push(None);
                    continue;
                }
                let path = segment_path(dir, seg_id);
                let file = File::open(&path).map_err(|err| {
                    StorageError::io(format!(
                        "failed to open sealed static segment {}: {err}",
                        path.display()
                    ))
                })?;
                // SAFETY: Sealed segments `< committed_head.segment_id` are immutable and
                // never truncated or modified while this `StaticFileStore` is open.
                let mmap = unsafe { MmapOptions::new().map(&file) }.map_err(|err| {
                    StorageError::io(format!(
                        "failed to mmap sealed static segment {}: {err}",
                        path.display()
                    ))
                })?;
                sealed_mmaps.push(Some(Arc::new(mmap)));
                // Mmap remains valid after dropping `file` on Unix and Windows;
                // avoid pinning one OS file descriptor per sealed segment (`EMFILE`).
                read_files.push(None);
            }
        }

        let active_path = segment_path(dir, committed_head.segment_id);
        let (write_file, active_read_file) = if read_only {
            let ro = if active_path.exists() {
                Some(Arc::new(File::open(&active_path).map_err(|err| {
                    StorageError::io(format!(
                        "failed to open read-only static segment {}: {err}",
                        active_path.display()
                    ))
                })?))
            } else if committed_head.offset > 0 {
                return Err(StorageError::backend(format!(
                    "read-only active static segment {} is missing (expected committed offset {})",
                    active_path.display(),
                    committed_head.offset
                )));
            } else {
                None
            };
            (None, ro)
        } else {
            let created = !active_path.exists();
            let wf = open_append_segment(&active_path, committed_head.offset)?;
            if created {
                neo_primitives::durable_fs::sync_parent_directory(&active_path).map_err(|err| {
                    StorageError::io(format!(
                        "failed syncing static file dir {}: {err}",
                        dir.display()
                    ))
                })?;
            }
            let rf = File::open(&active_path).map_err(|err| {
                StorageError::io(format!(
                    "failed to open reader for active static segment {}: {err}",
                    active_path.display()
                ))
            })?;
            (Some(wf), Some(Arc::new(rf)))
        };

        // Preload existing committed active segment prefix (up to segment_max_bytes) into
        // memory strictly from `active_read_file` so cold reads avoid OS file read syscalls
        // and never accidentally preload `seg_{N-1}` under segment ID `N`.
        let mut active_cache_bytes = Vec::new();
        if committed_head.offset > 0
            && committed_head.offset <= config.segment_max_bytes
            && let Some(rf) = active_read_file.as_ref()
        {
            let preload_len = committed_head.offset as usize;
            let mut buf = vec![0u8; preload_len];
            read_exact_at(rf, &mut buf, 0).map_err(|err| {
                StorageError::io(format!(
                    "failed preloading active static segment {}: {err}",
                    committed_head.segment_id
                ))
            })?;
            active_cache_bytes = buf;
        }

        if let Some(rf) = active_read_file {
            read_files.push(Some(rf));
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            config,
            read_only,
            pruned_floor: AtomicU32::new(pruned_floor),
            sealed_mmaps: RwLock::new(sealed_mmaps),
            read_files: RwLock::new(read_files),
            active_segment_cache: RwLock::new((committed_head.segment_id, active_cache_bytes)),
            segment_max_heights: RwLock::new(segment_max_heights),
            prune_gate: RwLock::new(()),
            pinned_heads: Mutex::new(Vec::new()),
            next_pin_id: AtomicU64::new(1),
            writer: Mutex::new(ActiveSegmentState {
                segment_id: committed_head.segment_id,
                offset: committed_head.offset,
                write_file,
                scratch: Vec::with_capacity(64 * 1024),
                pending_sealed_segments: Vec::new(),
                unsynced_sealed_segments: Vec::new(),
                dir_dirty: false,
            }),
        })
    }

    /// Returns the committed-or-current tail head `(segment_id, offset)`.
    #[must_use]
    pub fn current_head(&self) -> StaticFileHead {
        let guard = self.writer.lock();
        StaticFileHead {
            segment_id: guard.segment_id,
            offset: guard.offset,
        }
    }

    /// Appends a batch of cold payloads sequentially, writing each segment's
    /// framed records in a single OS write and returning `(refs, new_head)`.
    pub fn append_batch(
        &self,
        payloads: &[&[u8]],
        durable: bool,
    ) -> StorageResult<(Vec<StaticFileRef>, StaticFileHead)> {
        if self.read_only {
            return Err(StorageError::invalid_operation(
                "cannot append to read-only StaticFileStore",
            ));
        }
        if payloads.is_empty() {
            return Ok((Vec::new(), self.current_head()));
        }

        // Validate sizes and compress eligible payloads before acquiring the
        // writer lock so Zstd work never blocks concurrent readers or rollovers.
        let mut total_bytes = 0usize;
        for &payload in payloads {
            if payload.len() > MAX_STATIC_RECORD_BYTES {
                return Err(StorageError::invalid_operation(format!(
                    "static payload length {} exceeds maximum {MAX_STATIC_RECORD_BYTES}",
                    payload.len()
                )));
            }
            total_bytes = total_bytes.saturating_add(payload.len());
        }
        let prepared: Vec<(Cow<'_, [u8]>, u32)> =
            if payloads.len() >= 16 && total_bytes >= 256 * 1024 {
                let workers = std::thread::available_parallelism()
                    .map_or(1, usize::from)
                    .min(4)
                    .min(payloads.len() / 8)
                    .max(1);
                if workers <= 1 {
                    payloads
                        .iter()
                        .map(|&payload| prepare_static_payload(payload))
                        .collect()
                } else {
                    let chunk_size = payloads.len().div_ceil(workers);
                    let mut chunks: Vec<Vec<(Cow<'_, [u8]>, u32)>> = std::thread::scope(|scope| {
                        let handles: Vec<_> = payloads
                            .chunks(chunk_size)
                            .map(|slice| {
                                scope.spawn(move || {
                                    slice
                                        .iter()
                                        .map(|&payload| prepare_static_payload(payload))
                                        .collect::<Vec<_>>()
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|h| {
                                h.join()
                                    .expect("static payload compression thread panicked")
                            })
                            .collect()
                    });
                    let mut out = Vec::with_capacity(payloads.len());
                    for mut chunk in chunks.drain(..) {
                        out.append(&mut chunk);
                    }
                    out
                }
            } else {
                payloads
                    .iter()
                    .map(|&payload| prepare_static_payload(payload))
                    .collect()
            };

        let mut writer = self.writer.lock();
        let initial_head = StaticFileHead {
            segment_id: writer.segment_id,
            offset: writer.offset,
        };
        let mut refs = Vec::with_capacity(prepared.len());
        let write_result: StorageResult<()> = (|| {
            let mut idx = 0;

            while idx < prepared.len() {
                let (_, tagged_len) = &prepared[idx];
                let payload_len = *tagged_len & STATIC_LEN_MASK;
                let record_len = RECORD_HEADER_SIZE as u64 + u64::from(payload_len);

                if writer.offset > 0
                    && writer.offset.saturating_add(record_len) > self.config.segment_max_bytes
                {
                    // Always sync sealed segments before rollover so pointers stored
                    // in MDBX never reference un-flushed segment data across crashes.
                    self.rollover_locked(&mut writer, true)?;
                }

                // Pack consecutive payloads that fit into the current segment into a
                // single scratch write buffer to minimize OS write syscalls.
                writer.scratch.clear();
                let start_offset = writer.offset;
                let current_segment = writer.segment_id;

                while idx < prepared.len() {
                    let (ref item, tagged_len) = prepared[idx];
                    let on_disk_len = tagged_len & STATIC_LEN_MASK;
                    let item_record_len = RECORD_HEADER_SIZE as u64 + u64::from(on_disk_len);

                    if !writer.scratch.is_empty()
                        && writer.offset.saturating_add(item_record_len)
                            > self.config.segment_max_bytes
                    {
                        break;
                    }

                    let record_offset = writer.offset;
                    let checksum = xxh3_64(item);
                    writer.scratch.extend_from_slice(&tagged_len.to_le_bytes());
                    writer.scratch.extend_from_slice(&checksum.to_le_bytes());
                    writer.scratch.extend_from_slice(item);

                    refs.push(StaticFileRef {
                        segment_id: current_segment,
                        offset: record_offset,
                        len: tagged_len,
                    });

                    writer.offset = writer.offset.saturating_add(item_record_len);
                    idx += 1;

                    // If a single record exceeded segment_max_bytes on an empty segment,
                    // flush it now and roll on the next item if any remain.
                    if writer.offset >= self.config.segment_max_bytes {
                        break;
                    }
                }

                if !writer.scratch.is_empty() {
                    // Take buffer pointer via split borrow on writer fields.
                    let ActiveSegmentState {
                        write_file,
                        scratch,
                        offset,
                        ..
                    } = &mut *writer;
                    let file = write_file.as_mut().ok_or_else(|| {
                        StorageError::invalid_operation(
                            "active segment file is not open for writes",
                        )
                    })?;
                    file.write_all(scratch).map_err(|err| {
                        // Attempt to keep file length aligned to pre-write offset.
                        let _ = file.set_len(start_offset);
                        StorageError::io(format!(
                            "failed writing static segment {current_segment}: {err}"
                        ))
                    })?;
                    if *offset <= self.config.segment_max_bytes {
                        let mut cache = self.active_segment_cache.write();
                        if cache.0 == current_segment && cache.1.len() as u64 == start_offset {
                            cache.1.extend_from_slice(scratch);
                        }
                    }
                    if durable {
                        file.sync_data().map_err(|err| {
                            StorageError::io(format!(
                                "failed syncing static segment {current_segment}: {err}"
                            ))
                        })?;
                    }
                }
            }
            if durable {
                self.sync_unsynced_sealed_and_dir_locked(&mut writer, false)?;
            }
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = self.rollback_uncommitted_tail_locked(&mut writer, initial_head);
            return Err(err);
        }

        let head = StaticFileHead {
            segment_id: writer.segment_id,
            offset: writer.offset,
        };
        Ok((refs, head))
    }

    fn rollover_locked(&self, writer: &mut ActiveSegmentState, durable: bool) -> StorageResult<()> {
        let finished_id = writer.segment_id;
        if let Some(mut old_file) = writer.write_file.take() {
            old_file.flush().map_err(|err| {
                StorageError::io(format!(
                    "failed flushing static segment {finished_id}: {err}"
                ))
            })?;
            if durable {
                old_file.sync_data().map_err(|err| {
                    StorageError::io(format!(
                        "failed syncing static segment {finished_id}: {err}"
                    ))
                })?;
            } else {
                writer.unsynced_sealed_segments.push(finished_id);
            }
        }

        // Defer mmap publication until the outer MDBX transaction commits so a rollback
        // can safely truncate or delete uncommitted segments without conflicting with any
        // live memory map (`ERROR_USER_MAPPED_FILE` on Windows / `SIGBUS` UB on Unix).
        // Reads against `finished_id` before commit are served via `read_files`.
        writer.pending_sealed_segments.push(finished_id);

        let next_id = finished_id.checked_add(1).ok_or_else(|| {
            StorageError::invalid_operation("static segment id space exhausted (u32::MAX)")
        })?;
        let next_path = segment_path(&self.dir, next_id);
        let next_write = open_append_segment(&next_path, 0)?;
        writer.dir_dirty = true;
        let next_read = File::open(&next_path).map_err(|err| {
            StorageError::io(format!(
                "failed opening reader for static segment {}: {err}",
                next_path.display()
            ))
        })?;
        self.read_files.write().push(Some(Arc::new(next_read)));

        writer.segment_id = next_id;
        writer.offset = 0;
        writer.write_file = Some(next_write);
        {
            let mut cache = self.active_segment_cache.write();
            cache.0 = next_id;
            cache.1.clear();
        }
        Ok(())
    }

    /// Publishes any rolled-over segments into `sealed_mmaps` after the outer
    /// MDBX metadata transaction has durably committed their `StaticFileHead`.
    pub(crate) fn commit_sealed_segments(&self) {
        if self.read_only {
            return;
        }
        let mut writer = self.writer.lock();
        if writer.pending_sealed_segments.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut writer.pending_sealed_segments);
        for seg_id in pending {
            let expected_idx = seg_id as usize;
            let mut mmaps = self.sealed_mmaps.write();
            if mmaps.len() != expected_idx {
                continue;
            }
            let path = segment_path(&self.dir, seg_id);
            let mapped = File::open(&path).ok().and_then(|ro_file| {
                // SAFETY: The outer MDBX transaction has committed `StaticFileHead` past
                // `seg_id` and its write handle is closed; this segment is now permanently
                // immutable for the lifetime of this `StaticFileStore`.
                unsafe { MmapOptions::new().map(&ro_file) }
                    .ok()
                    .map(Arc::new)
            });
            let is_mapped = mapped.is_some();
            // Always push `Some` or `None` so `mmaps.len()` stays index-aligned with
            // segment IDs and a single failed mmap cannot disable sealing future segments.
            mmaps.push(mapped);
            drop(mmaps);
            if is_mapped {
                let mut rfiles = self.read_files.write();
                if let Some(slot) = rfiles.get_mut(expected_idx) {
                    *slot = None;
                }
            }
        }
    }

    /// Rolls back any payloads appended after `prev_head` when an outer
    /// transaction fails before committing metadata.
    pub(crate) fn rollback_uncommitted_tail(&self, prev_head: StaticFileHead) -> StorageResult<()> {
        if self.read_only {
            return Ok(());
        }
        let mut writer = self.writer.lock();
        self.rollback_uncommitted_tail_locked(&mut writer, prev_head)
    }

    fn rollback_uncommitted_tail_locked(
        &self,
        writer: &mut ActiveSegmentState,
        prev_head: StaticFileHead,
    ) -> StorageResult<()> {
        if writer.segment_id == prev_head.segment_id
            && writer.offset == prev_head.offset
            && writer.write_file.is_some()
            && writer.pending_sealed_segments.is_empty()
        {
            return Ok(());
        }
        if let Some((_, pinned)) = self
            .pinned_heads
            .lock()
            .iter()
            .max_by_key(|(_, h)| (h.segment_id, h.offset))
            && (prev_head.segment_id, prev_head.offset) < (pinned.segment_id, pinned.offset)
        {
            return Err(StorageError::invalid_operation(format!(
                "cannot rollback static files to ({}, {}) below pinned checkpoint head ({}, {})",
                prev_head.segment_id, prev_head.offset, pinned.segment_id, pinned.offset
            )));
        }

        // Release active write handle and all uncommitted read handles BEFORE
        // `recover_segments` truncates or deletes files (required on Windows).
        writer.write_file = None;
        writer.scratch.clear();
        writer.pending_sealed_segments.clear();
        writer
            .unsynced_sealed_segments
            .retain(|&id| id < prev_head.segment_id);
        {
            self.sealed_mmaps
                .write()
                .truncate(prev_head.segment_id as usize);
            self.read_files
                .write()
                .truncate(prev_head.segment_id as usize + 1);
        }
        {
            let mut heights = self.segment_max_heights.write();
            let before = heights.len();
            heights.retain(|&seg_id, _| seg_id < prev_head.segment_id);
            if heights.len() != before {
                write_segment_heights(&self.dir, &heights)?;
            }
        }

        recover_segments(
            &self.dir,
            prev_head,
            self.pruned_floor.load(Ordering::Acquire),
        )?;
        let active_path = segment_path(&self.dir, prev_head.segment_id);
        let write_file = open_append_segment(&active_path, prev_head.offset)?;
        writer.segment_id = prev_head.segment_id;
        writer.offset = prev_head.offset;
        writer.write_file = Some(write_file);
        {
            let mut cache = self.active_segment_cache.write();
            if cache.0 == prev_head.segment_id
                && let Ok(offset) = usize::try_from(prev_head.offset)
                && cache.1.len() >= offset
            {
                cache.1.truncate(offset);
            } else if prev_head.offset > 0
                && prev_head.offset <= self.config.segment_max_bytes
                && let Ok(offset) = usize::try_from(prev_head.offset)
                && let Some(Some(rf)) = self
                    .read_files
                    .read()
                    .get(prev_head.segment_id as usize)
                    .cloned()
            {
                let mut reloaded = vec![0u8; offset];
                if read_exact_at(&rf, &mut reloaded, 0).is_ok() {
                    *cache = (prev_head.segment_id, reloaded);
                } else {
                    *cache = (prev_head.segment_id, Vec::new());
                }
            } else {
                *cache = (prev_head.segment_id, Vec::new());
            }
        }
        Ok(())
    }

    /// Reads the cold payload addressed by `ptr`.
    pub fn read(&self, ptr: StaticFileRef) -> StorageResult<Vec<u8>> {
        self.with_payload(ptr, <[u8]>::to_vec)
    }

    /// Borrows the verified cold payload addressed by `ptr` and passes it to `f`
    /// without allocating a `Vec<u8>` on sealed `mmap` segments or the active
    /// segment RAM mirror.
    pub fn with_payload<R>(
        &self,
        ptr: StaticFileRef,
        f: impl FnOnce(&[u8]) -> R,
    ) -> StorageResult<R> {
        let _prune_guard = self.prune_gate.read();
        let seg_idx = ptr.segment_id as usize;
        let is_zstd = (ptr.len & STATIC_LEN_ZSTD_FLAG) != 0;
        let payload_len = ptr.stored_byte_len() as usize;
        if payload_len > MAX_STATIC_RECORD_BYTES {
            return Err(StorageError::backend(format!(
                "static file record payload length {payload_len} exceeds limit"
            )));
        }
        let total_len = RECORD_HEADER_SIZE.checked_add(payload_len).ok_or_else(|| {
            StorageError::backend("static file total record length overflow".to_string())
        })?;

        // Fast zero-copy path #1: sealed immutable mmap segments.
        if let Some(Some(mmap)) = self.sealed_mmaps.read().get(seg_idx).cloned() {
            let start = usize::try_from(ptr.offset).map_err(|_| {
                StorageError::backend("static file offset overflow usize".to_string())
            })?;
            let end = start.checked_add(total_len).ok_or_else(|| {
                StorageError::backend("static file record range overflow".to_string())
            })?;
            if end > mmap.len() {
                return Err(StorageError::backend(format!(
                    "static segment {} read out of bounds: {} > {}",
                    ptr.segment_id,
                    end,
                    mmap.len()
                )));
            }
            let payload = self.validate_frame_payload(ptr, &mmap[start..end])?;
            return deliver_static_payload(payload, is_zstd, f);
        }

        // Fast zero-syscall, zero-copy path #2: active segment RAM mirror.
        {
            let cache = self.active_segment_cache.read();
            if cache.0 == ptr.segment_id
                && let Ok(start) = usize::try_from(ptr.offset)
                && let Some(end) = start.checked_add(total_len)
                && end <= cache.1.len()
            {
                let payload = self.validate_frame_payload(ptr, &cache.1[start..end])?;
                return deliver_static_payload(payload, is_zstd, f);
            }
        }

        // Fallback positional OS read path (e.g. single record larger than `segment_max_bytes`).
        let file = self
            .read_files
            .read()
            .get(seg_idx)
            .and_then(Clone::clone)
            .ok_or_else(|| {
                StorageError::key_not_found(format!(
                    "static segment {} is not open or does not exist",
                    ptr.segment_id
                ))
            })?;
        let file_len = file
            .metadata()
            .map_err(|err| {
                StorageError::io(format!("failed reading static segment metadata: {err}"))
            })?
            .len();
        let end_u64 = ptr.offset.checked_add(total_len as u64).ok_or_else(|| {
            StorageError::backend("static file record end offset overflow".to_string())
        })?;
        if end_u64 > file_len {
            return Err(StorageError::backend(format!(
                "static segment {} read out of bounds: {} > {}",
                ptr.segment_id, end_u64, file_len
            )));
        }

        let mut buf = vec![0u8; total_len];
        read_exact_at(&file, &mut buf, ptr.offset).map_err(|err| {
            StorageError::io(format!(
                "failed positional read from static segment {} at offset {}: {err}",
                ptr.segment_id, ptr.offset
            ))
        })?;

        let payload = self.validate_frame_payload(ptr, &buf)?;
        deliver_static_payload(payload, is_zstd, f)
    }

    fn validate_frame_payload<'a>(
        &self,
        ptr: StaticFileRef,
        frame: &'a [u8],
    ) -> StorageResult<&'a [u8]> {
        if frame.len() < RECORD_HEADER_SIZE {
            return Err(StorageError::serialization(format!(
                "truncated static record header in segment {} at offset {}",
                ptr.segment_id, ptr.offset
            )));
        }
        let stored_len = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
        if stored_len != ptr.len {
            return Err(StorageError::serialization(format!(
                "static record length mismatch in segment {} at offset {}: pointer={}, stored={}",
                ptr.segment_id, ptr.offset, ptr.len, stored_len
            )));
        }
        let payload = &frame[RECORD_HEADER_SIZE..];
        if self.config.verify_checksums_on_read {
            let stored_checksum = u64::from_le_bytes([
                frame[4], frame[5], frame[6], frame[7], frame[8], frame[9], frame[10], frame[11],
            ]);
            let actual_checksum = xxh3_64(payload);
            if stored_checksum != actual_checksum {
                return Err(StorageError::serialization(format!(
                    "static record checksum mismatch in segment {} at offset {}: expected={stored_checksum:#018x}, actual={actual_checksum:#018x}",
                    ptr.segment_id, ptr.offset
                )));
            }
        }
        Ok(payload)
    }

    fn sync_unsynced_sealed_and_dir_locked(
        &self,
        writer: &mut ActiveSegmentState,
        force_dir_sync: bool,
    ) -> StorageResult<()> {
        while let Some(&seg_id) = writer.unsynced_sealed_segments.first() {
            let path = segment_path(&self.dir, seg_id);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .map_err(|err| {
                    StorageError::io(format!(
                        "failed opening sealed static segment {seg_id} for sync: {err}"
                    ))
                })?;
            file.sync_data().map_err(|err| {
                StorageError::io(format!(
                    "failed syncing sealed static segment {seg_id}: {err}"
                ))
            })?;
            writer.unsynced_sealed_segments.remove(0);
        }
        if force_dir_sync || writer.dir_dirty {
            neo_primitives::durable_fs::sync_parent_directory(&segment_path(
                &self.dir,
                writer.segment_id,
            ))
            .map_err(|err| {
                StorageError::io(format!(
                    "failed syncing static file dir {}: {err}",
                    self.dir.display()
                ))
            })?;
            writer.dir_dirty = false;
        }
        Ok(())
    }

    /// Flushes OS buffers for all unsynced sealed segments and the active segment
    /// file to durable storage.
    pub fn sync(&self) -> StorageResult<()> {
        if self.read_only {
            return Ok(());
        }
        let mut writer = self.writer.lock();
        self.sync_unsynced_sealed_and_dir_locked(&mut writer, true)?;
        if let Some(file) = writer.write_file.as_ref() {
            file.sync_data().map_err(|err| {
                StorageError::io(format!(
                    "failed syncing active static segment {}: {err}",
                    writer.segment_id
                ))
            })?;
        }
        Ok(())
    }

    /// Pins `committed_head` for an online checkpoint, pausing segment pruning
    /// and rejecting rollbacks below `committed_head` while allowing concurrent
    /// appends past `committed_head`.
    #[must_use]
    pub fn pin_committed_head(
        &self,
        committed_head: StaticFileHead,
    ) -> StaticFileCheckpointPin<'_> {
        let prune_guard = self.prune_gate.read();
        let pin_id = self.next_pin_id.fetch_add(1, Ordering::Relaxed);
        self.pinned_heads.lock().push((pin_id, committed_head));
        StaticFileCheckpointPin {
            store: self,
            pin_id,
            _prune_guard: prune_guard,
        }
    }

    /// Creates a consistent copy of cold segments up to `committed_head` inside `target_dir`.
    pub fn checkpoint(
        &self,
        target_dir: &Path,
        committed_head: StaticFileHead,
    ) -> StorageResult<()> {
        fs::create_dir_all(target_dir).map_err(|err| {
            StorageError::io(format!(
                "failed to create checkpoint static dir {}: {err}",
                target_dir.display()
            ))
        })?;

        let pruned_floor = self.pruned_floor.load(Ordering::Acquire);
        if pruned_floor > 0 {
            let floor_src = self.dir.join(PRUNED_FLOOR_FILE);
            if floor_src.exists() {
                copy_file_durable(&floor_src, &target_dir.join(PRUNED_FLOOR_FILE)).map_err(
                    |err| {
                        StorageError::io(format!(
                            "failed copying static pruned floor marker {}: {err}",
                            floor_src.display()
                        ))
                    },
                )?;
            } else {
                write_pruned_floor(target_dir, pruned_floor)?;
            }
        }
        {
            let heights: BTreeMap<u32, u32> = self
                .segment_max_heights
                .read()
                .iter()
                .filter(|&(&seg_id, _)| {
                    seg_id >= pruned_floor && seg_id <= committed_head.segment_id
                })
                .map(|(&seg_id, &max_h)| (seg_id, max_h))
                .collect();
            if !heights.is_empty() {
                write_segment_heights(target_dir, &heights)?;
            }
        }

        for seg_id in pruned_floor..=committed_head.segment_id {
            let src_path = segment_path(&self.dir, seg_id);
            let dst_path = segment_path(target_dir, seg_id);
            if seg_id < committed_head.segment_id {
                if !src_path.exists() {
                    return Err(StorageError::backend(format!(
                        "missing sealed static segment during checkpoint: {}",
                        src_path.display()
                    )));
                }
                copy_file_durable(&src_path, &dst_path).map_err(|err| {
                    StorageError::io(format!(
                        "failed copying sealed static segment {}: {err}",
                        src_path.display()
                    ))
                })?;
            } else {
                // Active tail segment: copy strictly up to `committed_head.offset`
                // so concurrent uncommitted appends cannot taint the checkpoint.
                let mut dst = File::create(&dst_path).map_err(|err| {
                    StorageError::io(format!(
                        "failed creating checkpoint active segment {}: {err}",
                        dst_path.display()
                    ))
                })?;
                if committed_head.offset > 0 {
                    let src = File::open(&src_path).map_err(|err| {
                        StorageError::io(format!(
                            "failed opening active segment {} for checkpoint: {err}",
                            src_path.display()
                        ))
                    })?;
                    copy_prefix_at(&src, &mut dst, committed_head.offset).map_err(|err| {
                        StorageError::io(format!(
                            "failed copying active static segment {} prefix: {err}",
                            src_path.display()
                        ))
                    })?;
                }
                dst.sync_all().map_err(|err| {
                    StorageError::io(format!(
                        "failed syncing checkpoint static segment {}: {err}",
                        dst_path.display()
                    ))
                })?;
            }
        }
        neo_primitives::durable_fs::sync_parent_directory(&segment_path(
            target_dir,
            committed_head.segment_id,
        ))
        .map_err(|err| {
            StorageError::io(format!(
                "failed syncing checkpoint static directory {}: {err}",
                target_dir.display()
            ))
        })?;
        Ok(())
    }

    /// Returns the lowest retained segment ID (segments strictly below this ID
    /// have been pruned and are no longer readable locally).
    #[must_use]
    pub fn pruned_floor(&self) -> u32 {
        self.pruned_floor.load(Ordering::Acquire)
    }

    /// Returns the currently active writable segment ID.
    #[must_use]
    pub fn active_segment_id(&self) -> u32 {
        self.writer.lock().segment_id
    }

    /// Returns the recorded inclusive maximum block height for `segment_id`, if indexed.
    #[must_use]
    pub fn segment_max_height(&self, segment_id: u32) -> Option<u32> {
        self.segment_max_heights.read().get(&segment_id).copied()
    }

    /// Monotonically records the inclusive maximum block height contained in `segment_id`
    /// and durably persists `seg_heights.meta`.
    pub fn record_segment_max_height(&self, segment_id: u32, max_height: u32) -> StorageResult<()> {
        if self.read_only {
            return Err(StorageError::invalid_operation(
                "cannot record segment height on a read-only StaticFileStore",
            ));
        }
        let mut heights = self.segment_max_heights.write();
        let entry = heights.entry(segment_id).or_insert(max_height);
        if max_height > *entry {
            *entry = max_height;
        }
        write_segment_heights(&self.dir, &heights)
    }

    /// Prunes the longest contiguous prefix of sealed, committed segments starting at
    /// [`Self::pruned_floor`] where every segment has a recorded `max_height < keep_from_height`.
    ///
    /// Stops immediately at the first unindexed segment or any segment whose recorded
    /// `max_height >= keep_from_height`, preventing accidental deletion of unindexed data.
    pub fn prune_sealed_segments_before_height(
        &self,
        keep_from_height: u32,
    ) -> StorageResult<(usize, u64)> {
        let current_floor = self.pruned_floor();
        let safe_limit = {
            let writer = self.writer.lock();
            writer
                .pending_sealed_segments
                .iter()
                .copied()
                .min()
                .map_or(writer.segment_id, |p| p.min(writer.segment_id))
        };
        let target_floor = {
            let heights = self.segment_max_heights.read();
            let mut next = current_floor;
            while next < safe_limit {
                match heights.get(&next) {
                    Some(&max_h) if max_h < keep_from_height => next += 1,
                    _ => break,
                }
            }
            next
        };
        if target_floor <= current_floor {
            return Ok((0, 0));
        }
        self.prune_sealed_segments_before(target_floor)
    }

    /// Prunes strictly sealed, committed cold segment files with `segment_id < min_segment_id`.
    ///
    /// Guarantees crash-safe ordering:
    /// 1. Never touches the active segment or any rolled-over segment awaiting outer MDBX commit.
    /// 2. Durably persists the raised `seg_floor.meta` marker before unlinking files so a
    ///    crash mid-unlink never causes reopen to mistake pruned segments for missing data.
    /// 3. Releases in-process `Mmap` and `File` handles before calling `remove_file`
    ///    (required on Windows to avoid sharing violations).
    ///
    /// Returns `(segments_removed, bytes_reclaimed)`.
    pub fn prune_sealed_segments_before(&self, min_segment_id: u32) -> StorageResult<(usize, u64)> {
        if self.read_only {
            return Err(StorageError::invalid_operation(
                "cannot prune segments on a read-only StaticFileStore",
            ));
        }
        let Some(_prune_guard) = self.prune_gate.try_write() else {
            return Ok((0, 0));
        };
        let mut writer = self.writer.lock();
        let current_floor = self.pruned_floor.load(Ordering::Acquire);
        let pending_min = writer.pending_sealed_segments.iter().copied().min();
        let safe_limit = pending_min.map_or(writer.segment_id, |p| p.min(writer.segment_id));
        let target_floor = min_segment_id.min(safe_limit);
        if target_floor <= current_floor {
            return Ok((0, 0));
        }

        // Persist floor durably before dropping handles or removing segment files.
        write_pruned_floor(&self.dir, target_floor)?;
        self.pruned_floor.store(target_floor, Ordering::Release);
        {
            let mut heights = self.segment_max_heights.write();
            let before = heights.len();
            heights.retain(|&seg_id, _| seg_id >= target_floor);
            if heights.len() != before {
                let _ = write_segment_heights(&self.dir, &heights);
            }
        }
        writer
            .unsynced_sealed_segments
            .retain(|&id| id >= target_floor);

        // Release in-process handles BEFORE unlinking so Windows never blocks deletion.
        {
            let mut mmaps = self.sealed_mmaps.write();
            let end = (target_floor as usize).min(mmaps.len());
            for slot in mmaps.iter_mut().take(end).skip(current_floor as usize) {
                *slot = None;
            }
        }
        {
            let mut files = self.read_files.write();
            let end = (target_floor as usize).min(files.len());
            for slot in files.iter_mut().take(end).skip(current_floor as usize) {
                *slot = None;
            }
        }

        let mut removed = 0usize;
        let mut reclaimed = 0u64;
        for seg_id in current_floor..target_floor {
            let path = segment_path(&self.dir, seg_id);
            let bytes = match fs::metadata(&path) {
                Ok(meta) => meta.len(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(StorageError::io(format!(
                        "failed stating static segment {} before prune: {err}",
                        path.display()
                    )));
                }
            };
            fs::remove_file(&path).map_err(|err| {
                StorageError::io(format!(
                    "failed removing pruned static segment {}: {err}",
                    path.display()
                ))
            })?;
            removed += 1;
            reclaimed = reclaimed.saturating_add(bytes);
        }
        Ok((removed, reclaimed))
    }

    /// Returns total bytes currently occupied on disk by all cold segment files.
    #[must_use]
    pub fn disk_usage_bytes(&self) -> u64 {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return 0;
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name();
                parse_segment_id(&name.to_string_lossy())?;
                entry.metadata().ok().map(|meta| meta.len())
            })
            .sum()
    }
}

#[inline]
fn segment_path(dir: &Path, segment_id: u32) -> PathBuf {
    dir.join(format!("seg_{segment_id:06}.dat"))
}

fn parse_segment_id(file_name: &str) -> Option<u32> {
    let rest = file_name.strip_prefix("seg_")?.strip_suffix(".dat")?;
    rest.parse::<u32>().ok()
}

fn read_pruned_floor(dir: &Path) -> StorageResult<u32> {
    let path = dir.join(PRUNED_FLOOR_FILE);
    if !path.exists() {
        return Ok(0);
    }
    let bytes = fs::read(&path).map_err(|err| {
        StorageError::io(format!(
            "failed reading static pruned floor marker {}: {err}",
            path.display()
        ))
    })?;
    let raw: [u8; 4] = bytes.as_slice().try_into().map_err(|_| {
        StorageError::backend(format!(
            "corrupt static pruned floor marker {} (expected 4 bytes, got {})",
            path.display(),
            bytes.len()
        ))
    })?;
    Ok(u32::from_le_bytes(raw))
}

fn read_segment_heights(dir: &Path) -> StorageResult<BTreeMap<u32, u32>> {
    let path = dir.join(SEGMENT_HEIGHTS_FILE);
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let bytes = fs::read(&path).map_err(|err| {
        StorageError::io(format!(
            "failed reading static segment height index {}: {err}",
            path.display()
        ))
    })?;
    if !bytes.len().is_multiple_of(8) {
        return Err(StorageError::backend(format!(
            "corrupt static segment height index {} (byte length {} not multiple of 8)",
            path.display(),
            bytes.len()
        )));
    }
    let mut map = BTreeMap::new();
    for chunk in bytes.as_chunks::<8>().0 {
        let seg_id = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let max_height = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        map.insert(seg_id, max_height);
    }
    Ok(map)
}

fn write_segment_heights(dir: &Path, heights: &BTreeMap<u32, u32>) -> StorageResult<()> {
    let tmp = dir.join(format!("{SEGMENT_HEIGHTS_FILE}.tmp"));
    let dst = dir.join(SEGMENT_HEIGHTS_FILE);
    let mut buf = Vec::with_capacity(heights.len() * 8);
    for (&seg_id, &max_height) in heights {
        buf.extend_from_slice(&seg_id.to_le_bytes());
        buf.extend_from_slice(&max_height.to_le_bytes());
    }
    let mut file = File::create(&tmp).map_err(|err| {
        StorageError::io(format!(
            "failed creating temp static segment height index {}: {err}",
            tmp.display()
        ))
    })?;
    file.write_all(&buf).map_err(|err| {
        StorageError::io(format!(
            "failed writing static segment height index {}: {err}",
            tmp.display()
        ))
    })?;
    file.sync_all().map_err(|err| {
        StorageError::io(format!(
            "failed syncing static segment height index {}: {err}",
            tmp.display()
        ))
    })?;
    drop(file);
    neo_primitives::durable_fs::replace_file_durable(&tmp, &dst).map_err(|err| {
        StorageError::io(format!(
            "failed replacing static segment height index {}: {err}",
            dst.display()
        ))
    })
}

fn write_pruned_floor(dir: &Path, floor: u32) -> StorageResult<()> {
    let tmp = dir.join(format!("{PRUNED_FLOOR_FILE}.tmp"));
    let dst = dir.join(PRUNED_FLOOR_FILE);
    let mut file = File::create(&tmp).map_err(|err| {
        StorageError::io(format!(
            "failed creating temp static pruned floor marker {}: {err}",
            tmp.display()
        ))
    })?;
    file.write_all(&floor.to_le_bytes()).map_err(|err| {
        StorageError::io(format!(
            "failed writing static pruned floor marker {}: {err}",
            tmp.display()
        ))
    })?;
    file.sync_all().map_err(|err| {
        StorageError::io(format!(
            "failed syncing static pruned floor marker {}: {err}",
            tmp.display()
        ))
    })?;
    drop(file);
    neo_primitives::durable_fs::replace_file_durable(&tmp, &dst).map_err(|err| {
        StorageError::io(format!(
            "failed replacing static pruned floor marker {}: {err}",
            dst.display()
        ))
    })?;
    Ok(())
}

fn recover_segments(
    dir: &Path,
    committed_head: StaticFileHead,
    pruned_floor: u32,
) -> StorageResult<()> {
    let entries = fs::read_dir(dir).map_err(|err| {
        StorageError::io(format!(
            "failed to read static file directory {}: {err}",
            dir.display()
        ))
    })?;

    for entry in entries {
        let entry = entry.map_err(|err| {
            StorageError::io(format!(
                "failed iterating static file directory {}: {err}",
                dir.display()
            ))
        })?;
        let name = entry.file_name();
        let Some(seg_id) = parse_segment_id(&name.to_string_lossy()) else {
            continue;
        };
        if seg_id > committed_head.segment_id || seg_id < pruned_floor {
            fs::remove_file(entry.path()).map_err(|err| {
                StorageError::io(format!(
                    "failed removing orphan/pruned static segment {}: {err}",
                    entry.path().display()
                ))
            })?;
        }
    }

    let active_path = segment_path(dir, committed_head.segment_id);
    if active_path.exists() {
        let meta = fs::metadata(&active_path).map_err(|err| {
            StorageError::io(format!(
                "failed inspecting active static segment {}: {err}",
                active_path.display()
            ))
        })?;
        if meta.len() < committed_head.offset {
            return Err(StorageError::backend(format!(
                "active static segment {} truncated below committed head: {} < {}",
                active_path.display(),
                meta.len(),
                committed_head.offset
            )));
        }
        if meta.len() > committed_head.offset {
            let file = OpenOptions::new()
                .write(true)
                .open(&active_path)
                .map_err(|err| {
                    StorageError::io(format!(
                        "failed opening static segment {} for tail recovery: {err}",
                        active_path.display()
                    ))
                })?;
            file.set_len(committed_head.offset).map_err(|err| {
                StorageError::io(format!(
                    "failed truncating uncommitted tail of {}: {err}",
                    active_path.display()
                ))
            })?;
            file.sync_data().map_err(|err| {
                StorageError::io(format!(
                    "failed syncing truncated segment {}: {err}",
                    active_path.display()
                ))
            })?;
        }
    } else if committed_head.offset > 0 {
        return Err(StorageError::backend(format!(
            "active static segment {} missing for committed offset {}",
            active_path.display(),
            committed_head.offset
        )));
    }

    Ok(())
}

fn open_append_segment(path: &Path, expected_offset: u64) -> StorageResult<File> {
    use std::io::Seek;

    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|err| {
            StorageError::io(format!(
                "failed opening static segment {}: {err}",
                path.display()
            ))
        })?;
    file.seek(std::io::SeekFrom::Start(expected_offset))
        .map_err(|err| {
            StorageError::io(format!(
                "failed seeking static segment {} to {}: {err}",
                path.display(),
                expected_offset
            ))
        })?;
    Ok(file)
}

#[cfg(windows)]
fn read_at_once(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(unix)]
fn read_at_once(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = read_at_once(file, buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF while reading static segment",
            ));
        }
        buf = &mut buf[n..];
        offset = offset.saturating_add(n as u64);
    }
    Ok(())
}

pub(super) fn copy_file_durable(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut reader = File::open(src)?;
    let mut writer = File::create(dst)?;
    std::io::copy(&mut reader, &mut writer)?;
    writer.sync_all()
}

pub(super) fn copy_prefix_at(src: &File, dst: &mut File, total_bytes: u64) -> std::io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut remaining = total_bytes;
    let mut offset = 0u64;
    while remaining > 0 {
        let chunk = (remaining as usize).min(buf.len());
        read_exact_at(src, &mut buf[..chunk], offset)?;
        dst.write_all(&buf[..chunk])?;
        remaining -= chunk as u64;
        offset += chunk as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn roundtrip_batch_rollover_and_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = StaticFileConfig {
            segment_max_bytes: 128,
            verify_checksums_on_read: true,
        };
        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");

        let payloads: Vec<Vec<u8>> = (0..10u8).map(|i| vec![i.wrapping_add(17); 48]).collect();
        let slices: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();

        let (refs, head) = store.append_batch(&slices, true).expect("append batch");
        assert_eq!(refs.len(), payloads.len());
        assert!(head.segment_id >= 2, "should have rolled across segments");

        for (ptr, expected) in refs.iter().zip(&payloads) {
            let actual = store.read(*ptr).expect("read");
            assert_eq!(&actual, expected);
        }

        // Reopen with committed head and confirm all sealed + active reads match.
        drop(store);
        let reopened = StaticFileStore::open(dir.path(), head, config, false).expect("reopen");
        for (ptr, expected) in refs.iter().zip(&payloads) {
            let actual = reopened.read(*ptr).expect("read after reopen");
            assert_eq!(&actual, expected);
        }
    }

    #[test]
    fn crash_recovery_truncates_uncommitted_tail_and_orphans() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = StaticFileConfig {
            segment_max_bytes: 256,
            verify_checksums_on_read: true,
        };

        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");
        let (refs_committed, committed_head) = store
            .append_batch(&[b"committed-alpha", b"committed-beta"], true)
            .expect("committed append");
        let (_refs_uncommitted, uncommitted_head) = store
            .append_batch(&[&[0xAA; 200], &[0xBB; 200]], false)
            .expect("uncommitted append");
        assert!(uncommitted_head.segment_id > committed_head.segment_id);
        drop(store);

        // Reopen at `committed_head` — simulates crash before MDBX commit.
        let recovered =
            StaticFileStore::open(dir.path(), committed_head, config, false).expect("recover");
        assert_eq!(
            recovered.read(refs_committed[0]).expect("r0"),
            b"committed-alpha"
        );
        assert_eq!(
            recovered.read(refs_committed[1]).expect("r1"),
            b"committed-beta"
        );
        assert!(!segment_path(dir.path(), uncommitted_head.segment_id).exists());
        assert_eq!(
            fs::metadata(segment_path(dir.path(), committed_head.segment_id))
                .expect("meta")
                .len(),
            committed_head.offset
        );
    }

    #[test]
    fn detects_payload_corruption_via_xxh3() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = StaticFileConfig {
            segment_max_bytes: 4096,
            verify_checksums_on_read: true,
        };
        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");
        let (refs, head) = store
            .append_batch(&[b"checksum-protected-payload"], true)
            .expect("append");
        drop(store);

        let seg0 = segment_path(dir.path(), 0);
        let mut raw = fs::read(&seg0).expect("read raw");
        // Flip one payload byte inside the frame.
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        fs::write(&seg0, raw).expect("corrupt raw");

        let reopened = StaticFileStore::open(dir.path(), head, config, true).expect("reopen ro");
        let err = reopened.read(refs[0]).expect_err("must detect corruption");
        assert!(matches!(err, StorageError::Serialization { .. }));
    }

    #[test]
    fn concurrent_reads_and_checkpoint_isolation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ckpt_dir = tempfile::tempdir().expect("ckpt");
        let config = StaticFileConfig {
            segment_max_bytes: 160,
            verify_checksums_on_read: true,
        };
        let store = Arc::new(
            StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
                .expect("open"),
        );

        let items: Vec<Vec<u8>> = (0..12u8).map(|i| vec![i; 60]).collect();
        let slices: Vec<&[u8]> = items.iter().map(Vec::as_slice).collect();
        let (refs, committed_head) = store.append_batch(&slices, true).expect("append");

        // Append extra uncommitted bytes after capturing `committed_head`.
        let _ = store
            .append_batch(&[b"trailing-uncommitted"], false)
            .expect("append extra");

        // Checkpoint strictly at `committed_head`.
        store
            .checkpoint(ckpt_dir.path(), committed_head)
            .expect("checkpoint");

        // Concurrent readers against live store while more writes happen.
        let mut handles = Vec::new();
        for _ in 0..4 {
            let store = Arc::clone(&store);
            let refs = refs.clone();
            let items = items.clone();
            handles.push(thread::spawn(move || {
                for (ptr, expected) in refs.iter().zip(&items) {
                    assert_eq!(&store.read(*ptr).expect("concurrent read"), expected);
                }
            }));
        }
        let _ = store
            .append_batch(&[b"concurrent-writer"], false)
            .expect("write");
        for handle in handles {
            handle.join().expect("join");
        }

        // Verify checkpoint has only committed data and reopens cleanly.
        let ckpt_store =
            StaticFileStore::open(ckpt_dir.path(), committed_head, config, false).expect("ckpt");
        for (ptr, expected) in refs.iter().zip(&items) {
            assert_eq!(&ckpt_store.read(*ptr).expect("ckpt read"), expected);
        }
    }

    #[test]
    fn prune_sealed_segments_releases_handles_reclaims_bytes_and_reopens_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ckpt_dir = tempfile::tempdir().expect("ckpt");
        let config = StaticFileConfig {
            segment_max_bytes: 120,
            verify_checksums_on_read: true,
        };
        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");

        let payloads: Vec<Vec<u8>> = (0..10u8).map(|i| vec![i + 1; 50]).collect();
        let slices: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();
        let (refs, head) = store.append_batch(&slices, true).expect("append");
        assert!(head.segment_id >= 3, "expected multiple rolled segments");
        store.commit_sealed_segments();

        // Append extra uncommitted segment and ensure pruning protects it.
        let (pending_refs, _) = store
            .append_batch(&[&[0xabu8; 50], &[0xcdu8; 50], &[0xefu8; 50]], false)
            .expect("pending append");
        assert!(!store.writer.lock().pending_sealed_segments.is_empty());

        let before_bytes = store.disk_usage_bytes();
        let (removed, reclaimed) = store
            .prune_sealed_segments_before(u32::MAX)
            .expect("prune safe limit");
        assert_eq!(removed, head.segment_id as usize);
        assert!(reclaimed > 0);
        assert_eq!(store.pruned_floor(), head.segment_id);
        assert_eq!(store.disk_usage_bytes(), before_bytes - reclaimed);

        // Pruned pointers fail closed; retained committed & pending pointers remain readable.
        let pruned_err = store.read(refs[0]).expect_err("pruned segment gone");
        assert!(matches!(pruned_err, StorageError::KeyNotFound { .. }));
        for (ptr, expected) in refs.iter().zip(&payloads) {
            if ptr.segment_id >= head.segment_id {
                assert_eq!(&store.read(*ptr).expect("retained read"), expected);
            }
        }
        for ptr in &pending_refs {
            assert!(store.read(*ptr).is_ok());
        }

        // Checkpoint and reopen after pruning both honor `seg_floor.meta`.
        store
            .checkpoint(ckpt_dir.path(), head)
            .expect("ckpt after prune");
        drop(store);

        let reopened = StaticFileStore::open(dir.path(), head, config, false).expect("reopen");
        assert_eq!(reopened.pruned_floor(), head.segment_id);
        assert!(reopened.read(refs[0]).is_err());
        for (ptr, expected) in refs.iter().zip(&payloads) {
            if ptr.segment_id >= head.segment_id {
                assert_eq!(
                    &reopened.read(*ptr).expect("reopen retained read"),
                    expected
                );
            }
        }
        let ckpt = StaticFileStore::open(ckpt_dir.path(), head, config, true).expect("reopen ckpt");
        assert_eq!(ckpt.pruned_floor(), head.segment_id);
        assert!(ckpt.read(refs[0]).is_err());
    }

    #[test]
    fn prune_sealed_segments_before_height_stops_at_unindexed_and_persists_index() {
        let dir = tempfile::tempdir().expect("dir");
        let config = StaticFileConfig {
            segment_max_bytes: 120,
            verify_checksums_on_read: true,
        };
        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");
        let payloads: Vec<Vec<u8>> = (0..8u8).map(|i| vec![i + 10; 50]).collect();
        let slices: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();
        let (refs, head) = store.append_batch(&slices, true).expect("append");
        assert!(head.segment_id >= 3, "need >= 3 sealed segments");
        store.commit_sealed_segments();

        // Unindexed segments must refuse pruning.
        let (removed, _) = store
            .prune_sealed_segments_before_height(10_000)
            .expect("unindexed noop");
        assert_eq!(removed, 0);

        // Index seg 0 (<= 100), leave seg 1 unindexed, index seg 2 (<= 150).
        store.record_segment_max_height(0, 100).expect("rec 0");
        store.record_segment_max_height(0, 50).expect("monotonic");
        assert_eq!(store.segment_max_height(0), Some(100));
        store.record_segment_max_height(2, 150).expect("rec 2");

        // Must prune only seg 0 and stop before unindexed seg 1.
        let (removed, reclaimed) = store
            .prune_sealed_segments_before_height(200)
            .expect("prune contiguously");
        assert_eq!(removed, 1);
        assert!(reclaimed > 0);
        assert_eq!(store.pruned_floor(), 1);
        assert!(store.segment_max_height(0).is_none());
        assert_eq!(store.segment_max_height(2), Some(150));
        assert!(store.read(refs[0]).is_err());

        drop(store);
        let reopened = StaticFileStore::open(dir.path(), head, config, false).expect("reopen");
        assert_eq!(reopened.pruned_floor(), 1);
        assert_eq!(reopened.segment_max_height(2), Some(150));

        // Checkpoint must preserve both `seg_floor.meta` and `seg_heights.meta`.
        let ckpt_dir = tempfile::tempdir().expect("ckpt");
        reopened
            .checkpoint(ckpt_dir.path(), head)
            .expect("checkpoint");
        let ckpt_reopened =
            StaticFileStore::open(ckpt_dir.path(), head, config, false).expect("ckpt reopen");
        assert_eq!(ckpt_reopened.pruned_floor(), 1);
        assert_eq!(ckpt_reopened.segment_max_height(2), Some(150));
        drop(ckpt_reopened);

        // Now index seg 1 (<= 250): keep_from_height=200 must leave seg 1 intact.
        reopened.record_segment_max_height(1, 250).expect("rec 1");
        assert_eq!(
            reopened
                .prune_sealed_segments_before_height(200)
                .expect("retain 1")
                .0,
            0
        );
        // keep_from_height=251 prunes seg 1 and seg 2.
        assert_eq!(
            reopened
                .prune_sealed_segments_before_height(251)
                .expect("prune 1..=2")
                .0,
            2
        );
        assert_eq!(reopened.pruned_floor(), 3);
    }

    #[test]
    fn zstd_compression_roundtrip_reopen_and_uncompressed_backward_compat() {
        let dir = tempfile::tempdir().expect("dir");
        let config = StaticFileConfig {
            segment_max_bytes: 16 * 1024,
            verify_checksums_on_read: true,
        };
        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");

        let compressible = vec![0x5Au8; 4096];
        let tiny_raw = b"small-payload-below-threshold".to_vec();
        let (refs, head) = store
            .append_batch(&[compressible.as_slice(), tiny_raw.as_slice()], true)
            .expect("append");

        assert_ne!(
            refs[0].len & STATIC_LEN_ZSTD_FLAG,
            0,
            "large compressible payload should set Zstd flag"
        );
        assert!(
            (refs[0].stored_byte_len() as usize) < compressible.len(),
            "compressed stored len ({}) should be smaller than raw ({})",
            refs[0].stored_byte_len(),
            compressible.len()
        );
        assert_eq!(
            refs[1].len & STATIC_LEN_ZSTD_FLAG,
            0,
            "small payload below threshold should stay raw"
        );
        assert_eq!(refs[1].stored_byte_len() as usize, tiny_raw.len());

        assert_eq!(store.read(refs[0]).expect("read zstd"), compressible);
        assert_eq!(store.read(refs[1]).expect("read raw"), tiny_raw);

        // Reopen in read-only mode (mmap + active) and verify both records round-trip cleanly.
        drop(store);
        let reopened = StaticFileStore::open(dir.path(), head, config, true).expect("reopen");
        assert_eq!(reopened.read(refs[0]).expect("reopen zstd"), compressible);
        assert_eq!(reopened.read(refs[1]).expect("reopen raw"), tiny_raw);
    }

    #[test]
    fn test_open_prunes_stale_seg_heights() {
        let dir = tempfile::tempdir().expect("dir");
        let config = StaticFileConfig {
            segment_max_bytes: 128,
            verify_checksums_on_read: true,
        };
        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");
        store.record_segment_max_height(0, 10).expect("h0");
        store.record_segment_max_height(1, 20).expect("h1");
        drop(store);
        // Reopening at head segment 0 must clear stale entries >= 0.
        let reopened = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("reopen");
        assert!(reopened.segment_max_height(0).is_none());
        assert!(reopened.segment_max_height(1).is_none());
    }

    #[test]
    fn test_durable_append_flushes_unsynced_sealed() {
        let dir = tempfile::tempdir().expect("dir");
        let config = StaticFileConfig {
            segment_max_bytes: 64,
            verify_checksums_on_read: true,
        };
        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");
        let payload = vec![0xABu8; 40];
        // Non-durable writes force rollover: segment 0 is already synced on rollover,
        // while the new segment directory entry leaves `dir_dirty` set.
        let _ = store
            .append_batch(&[&payload, &payload], false)
            .expect("rollover");
        {
            let mut writer = store.writer.lock();
            assert!(writer.dir_dirty);
            // Also seed an unsynced sealed segment id to exercise draining.
            writer.unsynced_sealed_segments.push(0);
        }
        // Durable append must drain prior unsynced sealed segments and clear dir_dirty.
        let _ = store
            .append_batch(&[&payload], true)
            .expect("durable append");
        let writer = store.writer.lock();
        assert!(writer.unsynced_sealed_segments.is_empty());
        assert!(!writer.dir_dirty);
    }

    #[test]
    fn test_rollback_refuses_below_highest_pinned_head() {
        let dir = tempfile::tempdir().expect("dir");
        let config = StaticFileConfig {
            segment_max_bytes: 1024,
            verify_checksums_on_read: true,
        };
        let store = StaticFileStore::open(dir.path(), StaticFileHead::default(), config, false)
            .expect("open");
        let payload = vec![0xCDu8; 600];
        let _ = store.append_batch(&[&payload], true).expect("append");
        {
            let mut pins = store.pinned_heads.lock();
            pins.push((
                1,
                StaticFileHead {
                    segment_id: 0,
                    offset: 100,
                },
            ));
            pins.push((
                2,
                StaticFileHead {
                    segment_id: 0,
                    offset: 500,
                },
            ));
        }
        let mut writer = store.writer.lock();
        let err = store
            .rollback_uncommitted_tail_locked(
                &mut writer,
                StaticFileHead {
                    segment_id: 0,
                    offset: 200,
                },
            )
            .unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
        drop(writer);
        store.pinned_heads.lock().clear();
    }
}
