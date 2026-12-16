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
//! - Crash recovery is guaranteed because the authoritative `(segment_id, offset)`
//!   write head is committed atomically inside the hot `MDBX` metadata table; any
//!   uncommitted trailing bytes left by a crash are truncated away on reopen before
//!   any memory maps are created.

use crate::error::{StorageError, StorageResult};
use memmap2::{Mmap, MmapOptions};
use parking_lot::{Mutex, RwLock};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xxhash_rust::xxh3::xxh3_64;

/// Size in bytes of the fixed record header `[len: u32 LE][checksum: u64 LE]`.
const RECORD_HEADER_SIZE: usize = 12;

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
}

/// Segmented append-only cold payload store backed by immutable `mmap` segments
/// and lock-free positional reads on the active tail segment.
pub struct StaticFileStore {
    dir: PathBuf,
    config: StaticFileConfig,
    read_only: bool,
    /// Sealed immutable segments (`0..active_segment_id`), indexed by `segment_id`.
    sealed_mmaps: RwLock<Vec<Arc<Mmap>>>,
    /// Open read-only file handles indexed by `segment_id` for tail/active fallback reads.
    read_files: RwLock<Vec<Arc<File>>>,
    /// In-memory mirror `(segment_id, raw_bytes)` of the active segment for zero-syscall reads.
    active_segment_cache: RwLock<(u32, Vec<u8>)>,
    writer: Mutex<ActiveSegmentState>,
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
            recover_segments(dir, committed_head)?;
        } else if !dir.exists() && (committed_head.segment_id > 0 || committed_head.offset > 0) {
            return Err(StorageError::backend(format!(
                "static file directory missing for committed head: {}",
                dir.display()
            )));
        }

        let mut sealed_mmaps = Vec::with_capacity(committed_head.segment_id as usize);
        let mut read_files = Vec::with_capacity(committed_head.segment_id as usize + 1);

        if dir.exists() {
            for seg_id in 0..committed_head.segment_id {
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
                sealed_mmaps.push(Arc::new(mmap));
                read_files.push(Arc::new(file));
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
            } else {
                None
            };
            (None, ro)
        } else {
            let wf = open_append_segment(&active_path, committed_head.offset)?;
            let rf = File::open(&active_path).map_err(|err| {
                StorageError::io(format!(
                    "failed to open reader for active static segment {}: {err}",
                    active_path.display()
                ))
            })?;
            (Some(wf), Some(Arc::new(rf)))
        };

        if let Some(rf) = active_read_file {
            read_files.push(rf);
        }

        // Preload existing committed active segment prefix (up to segment_max_bytes) into
        // memory so cold reads on the active tail segment avoid OS file read syscalls.
        let mut active_cache_bytes = Vec::new();
        if committed_head.offset > 0
            && committed_head.offset <= config.segment_max_bytes
            && let Some(rf) = read_files.last()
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

        Ok(Self {
            dir: dir.to_path_buf(),
            config,
            read_only,
            sealed_mmaps: RwLock::new(sealed_mmaps),
            read_files: RwLock::new(read_files),
            active_segment_cache: RwLock::new((committed_head.segment_id, active_cache_bytes)),
            writer: Mutex::new(ActiveSegmentState {
                segment_id: committed_head.segment_id,
                offset: committed_head.offset,
                write_file,
                scratch: Vec::with_capacity(64 * 1024),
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

        let mut writer = self.writer.lock();
        let initial_head = StaticFileHead {
            segment_id: writer.segment_id,
            offset: writer.offset,
        };
        let mut refs = Vec::with_capacity(payloads.len());
        let write_result: StorageResult<()> = (|| {
            let mut idx = 0;

            while idx < payloads.len() {
                let payload = payloads[idx];
                let payload_len = u32::try_from(payload.len()).map_err(|_| {
                    StorageError::invalid_operation(format!(
                        "static payload length {} exceeds u32::MAX",
                        payload.len()
                    ))
                })?;
                let record_len = RECORD_HEADER_SIZE as u64 + u64::from(payload_len);

                if writer.offset > 0
                    && writer.offset.saturating_add(record_len) > self.config.segment_max_bytes
                {
                    self.rollover_locked(&mut writer, durable)?;
                }

                // Pack consecutive payloads that fit into the current segment into a
                // single scratch write buffer to minimize OS write syscalls.
                writer.scratch.clear();
                let start_offset = writer.offset;
                let current_segment = writer.segment_id;

                while idx < payloads.len() {
                    let item = payloads[idx];
                    let item_len = u32::try_from(item.len()).map_err(|_| {
                        StorageError::invalid_operation(format!(
                            "static payload length {} exceeds u32::MAX",
                            item.len()
                        ))
                    })?;
                    let item_record_len = RECORD_HEADER_SIZE as u64 + u64::from(item_len);

                    if !writer.scratch.is_empty()
                        && writer.offset.saturating_add(item_record_len)
                            > self.config.segment_max_bytes
                    {
                        break;
                    }

                    let record_offset = writer.offset;
                    let checksum = xxh3_64(item);
                    writer.scratch.extend_from_slice(&item_len.to_le_bytes());
                    writer.scratch.extend_from_slice(&checksum.to_le_bytes());
                    writer.scratch.extend_from_slice(item);

                    refs.push(StaticFileRef {
                        segment_id: current_segment,
                        offset: record_offset,
                        len: item_len,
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
            }
        }

        // Open immutable mmap for the finished segment.
        let finished_path = segment_path(&self.dir, finished_id);
        let ro_file = File::open(&finished_path).map_err(|err| {
            StorageError::io(format!(
                "failed opening sealed segment {}: {err}",
                finished_path.display()
            ))
        })?;
        // SAFETY: The old write handle was flushed and closed above; this segment
        // is immutable for the rest of its lifetime.
        let mmap = unsafe { MmapOptions::new().map(&ro_file) }.map_err(|err| {
            StorageError::io(format!(
                "failed mapping sealed segment {}: {err}",
                finished_path.display()
            ))
        })?;
        self.sealed_mmaps.write().push(Arc::new(mmap));

        let next_id = finished_id.checked_add(1).ok_or_else(|| {
            StorageError::invalid_operation("static segment id space exhausted (u32::MAX)")
        })?;
        let next_path = segment_path(&self.dir, next_id);
        let next_write = open_append_segment(&next_path, 0)?;
        let next_read = File::open(&next_path).map_err(|err| {
            StorageError::io(format!(
                "failed opening reader for static segment {}: {err}",
                next_path.display()
            ))
        })?;
        self.read_files.write().push(Arc::new(next_read));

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
        if writer.segment_id == prev_head.segment_id && writer.offset == prev_head.offset {
            return Ok(());
        }

        writer.scratch.clear();
        {
            self.sealed_mmaps
                .write()
                .truncate(prev_head.segment_id as usize);
            self.read_files
                .write()
                .truncate(prev_head.segment_id as usize + 1);
        }

        recover_segments(&self.dir, prev_head)?;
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
            } else {
                *cache = (prev_head.segment_id, Vec::new());
            }
        }
        Ok(())
    }

    /// Reads the cold payload addressed by `ptr`.
    pub fn read(&self, ptr: StaticFileRef) -> StorageResult<Vec<u8>> {
        const MAX_STATIC_RECORD_BYTES: usize = 64 * 1024 * 1024;
        let seg_idx = ptr.segment_id as usize;
        let payload_len = ptr.len as usize;
        if payload_len > MAX_STATIC_RECORD_BYTES {
            return Err(StorageError::backend(format!(
                "static file record payload length {payload_len} exceeds limit"
            )));
        }
        let total_len = RECORD_HEADER_SIZE.checked_add(payload_len).ok_or_else(|| {
            StorageError::backend("static file total record length overflow".to_string())
        })?;

        // Fast zero-copy path #1: sealed immutable mmap segments.
        if let Some(mmap) = self.sealed_mmaps.read().get(seg_idx).cloned() {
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
            return self.decode_frame(ptr, &mmap[start..end]);
        }

        // Fast zero-syscall path #2: active segment RAM mirror.
        {
            let cache = self.active_segment_cache.read();
            if cache.0 == ptr.segment_id
                && let Ok(start) = usize::try_from(ptr.offset)
                && let Some(end) = start.checked_add(total_len)
                && end <= cache.1.len()
            {
                return self.decode_frame(ptr, &cache.1[start..end]);
            }
        }

        // Fallback positional OS read path (e.g. single record larger than `segment_max_bytes`).
        let file = self
            .read_files
            .read()
            .get(seg_idx)
            .cloned()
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

        self.decode_frame(ptr, &buf)
    }

    fn decode_frame(&self, ptr: StaticFileRef, frame: &[u8]) -> StorageResult<Vec<u8>> {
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
        Ok(payload.to_vec())
    }

    /// Flushes OS buffers for the active segment file to durable storage.
    pub fn sync(&self) -> StorageResult<()> {
        if self.read_only {
            return Ok(());
        }
        let writer = self.writer.lock();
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

        for seg_id in 0..=committed_head.segment_id {
            let src_path = segment_path(&self.dir, seg_id);
            let dst_path = segment_path(target_dir, seg_id);
            if seg_id < committed_head.segment_id {
                if !src_path.exists() {
                    return Err(StorageError::backend(format!(
                        "missing sealed static segment during checkpoint: {}",
                        src_path.display()
                    )));
                }
                fs::copy(&src_path, &dst_path).map_err(|err| {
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
                dst.sync_data().map_err(|err| {
                    StorageError::io(format!(
                        "failed syncing checkpoint static segment {}: {err}",
                        dst_path.display()
                    ))
                })?;
            }
        }
        Ok(())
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

fn recover_segments(dir: &Path, committed_head: StaticFileHead) -> StorageResult<()> {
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
        if seg_id > committed_head.segment_id {
            fs::remove_file(entry.path()).map_err(|err| {
                StorageError::io(format!(
                    "failed removing orphan static segment {}: {err}",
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

fn copy_prefix_at(src: &File, dst: &mut File, total_bytes: u64) -> std::io::Result<()> {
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
}
