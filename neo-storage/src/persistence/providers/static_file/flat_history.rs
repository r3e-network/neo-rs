//! Append-only flat historical state-changeset store backed by [`StaticFileStore`].
//!
//! Stores per-block reverse pre-image deltas `(key, prev_value)` sequentially in
//! checksummed `mmap` cold segment files alongside a fixed-width 16-byte-per-height
//! pointer table (`height_index.dat`). Together with the pruned [`PathTrie`](neo_cryptography)
//! baseline, this replaces hash-keyed reference-counted (`0xf0`) MPT history nodes
//! with compact sequential I/O and O(1) height lookup.
//!
//! # On-disk format
//! - `seg_<id>.dat`: standard [`StaticFileStore`] segments holding encoded [`FlatHistoryRecord`]s.
//! - `height_index.dat`: entry `h` at byte offset `h * 16` stores a [`StaticFileRef`]
//!   (all zeros denotes an unpopulated slot).
//! - `history_head.meta`: 24-byte durable header `[next_height: u32 LE][segment_id: u32 LE][offset: u64 LE][xxh3_64: u64 LE]`.

use super::{StaticFileConfig, StaticFileHead, StaticFileRef, StaticFileStore};
use crate::error::{StorageError, StorageResult};
use parking_lot::Mutex;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use xxhash_rust::xxh3::xxh3_64;

const RECORD_VERSION: u8 = 1;
const HEAD_META_FILE: &str = "history_head.meta";
const HEIGHT_INDEX_FILE: &str = "height_index.dat";
const HEAD_META_BYTES: usize = 24;
const INDEX_ENTRY_BYTES: u64 = StaticFileRef::ENCODED_SIZE as u64;
const MAX_RECORD_ENTRIES: u32 = 1_000_000;
const MAX_KEY_BYTES: usize = 1024 * 1024;
const MAX_VALUE_BYTES: usize = 16 * 1024 * 1024;

/// Reverse pre-image changeset for a single committed block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatHistoryRecord {
    /// Block height (`>= 0`).
    pub height: u32,
    /// State root hash immediately before this block (`[0; 32]` for genesis).
    pub prev_root: [u8; 32],
    /// State root hash immediately after this block.
    pub new_root: [u8; 32],
    /// Ordered reverse operations `(raw_storage_key, previous_value)` that roll
    /// `new_root` back to `prev_root`. `None` deletes a key added in this block.
    pub reverse_changes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Encodes a [`FlatHistoryRecord`] into a compact, deterministic binary frame.
pub fn encode_flat_history_record(record: &FlatHistoryRecord) -> StorageResult<Vec<u8>> {
    let entry_count = u32::try_from(record.reverse_changes.len()).map_err(|_| {
        StorageError::invalid_operation("flat history entry count exceeds u32::MAX")
    })?;
    if entry_count > MAX_RECORD_ENTRIES {
        return Err(StorageError::invalid_operation(format!(
            "flat history entry count {entry_count} exceeds limit {MAX_RECORD_ENTRIES}"
        )));
    }
    let estimated = 1
        + 4
        + 32
        + 32
        + 4
        + record.reverse_changes.iter().fold(0usize, |acc, (k, v)| {
            acc.saturating_add(4)
                .saturating_add(k.len())
                .saturating_add(1)
                .saturating_add(v.as_ref().map_or(0, |b| 4 + b.len()))
        });
    let mut buf = Vec::with_capacity(estimated);
    buf.push(RECORD_VERSION);
    buf.extend_from_slice(&record.height.to_le_bytes());
    buf.extend_from_slice(&record.prev_root);
    buf.extend_from_slice(&record.new_root);
    buf.extend_from_slice(&entry_count.to_le_bytes());

    for (key, value) in &record.reverse_changes {
        if key.len() > MAX_KEY_BYTES {
            return Err(StorageError::invalid_operation(format!(
                "flat history key length {} exceeds limit {MAX_KEY_BYTES}",
                key.len()
            )));
        }
        let key_len = u32::try_from(key.len()).map_err(|_| {
            StorageError::invalid_operation("flat history key length exceeds u32::MAX")
        })?;
        buf.extend_from_slice(&key_len.to_le_bytes());
        buf.extend_from_slice(key);
        match value {
            None => buf.push(0),
            Some(bytes) => {
                if bytes.len() > MAX_VALUE_BYTES {
                    return Err(StorageError::invalid_operation(format!(
                        "flat history value length {} exceeds limit {MAX_VALUE_BYTES}",
                        bytes.len()
                    )));
                }
                let val_len = u32::try_from(bytes.len()).map_err(|_| {
                    StorageError::invalid_operation("flat history value length exceeds u32::MAX")
                })?;
                buf.push(1);
                buf.extend_from_slice(&val_len.to_le_bytes());
                buf.extend_from_slice(bytes);
            }
        }
    }
    Ok(buf)
}

/// Strictly decodes a [`FlatHistoryRecord`], failing closed on version mismatch,
/// length overflows, invalid tags, or trailing bytes.
pub fn decode_flat_history_record(bytes: &[u8]) -> StorageResult<FlatHistoryRecord> {
    if bytes.len() < 1 + 4 + 32 + 32 + 4 {
        return Err(StorageError::serialization(
            "truncated flat history record header",
        ));
    }
    let version = bytes[0];
    if version != RECORD_VERSION {
        return Err(StorageError::serialization(format!(
            "unsupported flat history record version {version}"
        )));
    }
    let height = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let mut prev_root = [0u8; 32];
    prev_root.copy_from_slice(&bytes[5..37]);
    let mut new_root = [0u8; 32];
    new_root.copy_from_slice(&bytes[37..69]);
    let entry_count = u32::from_le_bytes([bytes[69], bytes[70], bytes[71], bytes[72]]);
    if entry_count > MAX_RECORD_ENTRIES {
        return Err(StorageError::serialization(format!(
            "flat history record entry count {entry_count} exceeds limit {MAX_RECORD_ENTRIES}"
        )));
    }

    let mut offset = 73usize;
    let mut reverse_changes = Vec::with_capacity((entry_count as usize).min(1024));
    for _ in 0..entry_count {
        let key_len = read_u32_le(bytes, &mut offset)? as usize;
        if key_len > MAX_KEY_BYTES || offset.saturating_add(key_len) > bytes.len() {
            return Err(StorageError::serialization(
                "flat history record key out of bounds",
            ));
        }
        let key = bytes[offset..offset + key_len].to_vec();
        offset += key_len;
        if offset >= bytes.len() {
            return Err(StorageError::serialization(
                "truncated flat history value tag",
            ));
        }
        let tag = bytes[offset];
        offset += 1;
        let value = match tag {
            0 => None,
            1 => {
                let val_len = read_u32_le(bytes, &mut offset)? as usize;
                if val_len > MAX_VALUE_BYTES || offset.saturating_add(val_len) > bytes.len() {
                    return Err(StorageError::serialization(
                        "flat history record value out of bounds",
                    ));
                }
                let val = bytes[offset..offset + val_len].to_vec();
                offset += val_len;
                Some(val)
            }
            other => {
                return Err(StorageError::serialization(format!(
                    "invalid flat history value tag {other}"
                )));
            }
        };
        reverse_changes.push((key, value));
    }
    if offset != bytes.len() {
        return Err(StorageError::serialization(
            "trailing bytes in flat history record",
        ));
    }
    Ok(FlatHistoryRecord {
        height,
        prev_root,
        new_root,
        reverse_changes,
    })
}

fn read_u32_le(bytes: &[u8], offset: &mut usize) -> StorageResult<u32> {
    let end = offset.saturating_add(4);
    if end > bytes.len() {
        return Err(StorageError::serialization(
            "unexpected end of flat history record",
        ));
    }
    let val = u32::from_le_bytes([
        bytes[*offset],
        bytes[*offset + 1],
        bytes[*offset + 2],
        bytes[*offset + 3],
    ]);
    *offset = end;
    Ok(val)
}

#[derive(Debug, Clone, Copy, Default)]
struct HistoryHeadMeta {
    next_height: u32,
    static_head: StaticFileHead,
}

impl HistoryHeadMeta {
    fn encode(self) -> [u8; HEAD_META_BYTES] {
        let mut buf = [0u8; HEAD_META_BYTES];
        buf[0..4].copy_from_slice(&self.next_height.to_le_bytes());
        buf[4..16].copy_from_slice(&self.static_head.encode());
        let checksum = xxh3_64(&buf[0..16]);
        buf[16..24].copy_from_slice(&checksum.to_le_bytes());
        buf
    }

    fn decode(bytes: &[u8]) -> StorageResult<Self> {
        if bytes.len() != HEAD_META_BYTES {
            return Err(StorageError::serialization(
                "corrupt flat history head metadata length",
            ));
        }
        let expected = u64::from_le_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]);
        let actual = xxh3_64(&bytes[0..16]);
        if actual != expected {
            return Err(StorageError::serialization(
                "flat history head metadata checksum mismatch",
            ));
        }
        let next_height = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let static_head = StaticFileHead::decode(&bytes[4..16]).ok_or_else(|| {
            StorageError::serialization("corrupt static head in flat history metadata")
        })?;
        Ok(Self {
            next_height,
            static_head,
        })
    }
}

struct HistoryWriterState {
    next_height: u32,
    index_file: Option<File>,
    meta_dirty: bool,
}

/// Crash-safe, append-only flat history store for per-block reverse state deltas.
pub struct FlatHistoryStore {
    dir: PathBuf,
    segments: StaticFileStore,
    read_only: bool,
    index_path: PathBuf,
    meta_path: PathBuf,
    /// Lazily opened read-only handle to `height_index.dat` for lock-free
    /// positional `read_exact_at` / `seek_read` lookups without per-call `open()`.
    index_reader: OnceLock<File>,
    writer: Mutex<HistoryWriterState>,
}

impl std::fmt::Debug for FlatHistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlatHistoryStore")
            .field("dir", &self.dir)
            .field("read_only", &self.read_only)
            .field(
                "next_height",
                &self.writer.try_lock().map(|g| g.next_height),
            )
            .finish_non_exhaustive()
    }
}

impl FlatHistoryStore {
    /// Opens or creates a [`FlatHistoryStore`] in `dir`, truncating any uncommitted
    /// tail past the checksummed `history_head.meta` cursor before mapping segments.
    pub fn open(dir: &Path, config: StaticFileConfig, read_only: bool) -> StorageResult<Self> {
        let meta_path = dir.join(HEAD_META_FILE);
        let index_path = dir.join(HEIGHT_INDEX_FILE);
        if !read_only {
            fs::create_dir_all(dir).map_err(|e| {
                StorageError::io(format!(
                    "failed to create flat history directory {}: {e}",
                    dir.display()
                ))
            })?;
        }

        let head_meta = if meta_path.exists() {
            let bytes = fs::read(&meta_path).map_err(|e| {
                StorageError::io(format!(
                    "failed to read flat history head metadata {}: {e}",
                    meta_path.display()
                ))
            })?;
            HistoryHeadMeta::decode(&bytes)?
        } else {
            HistoryHeadMeta::default()
        };

        let segments = StaticFileStore::open(dir, head_meta.static_head, config, read_only)?;

        let index_file = if read_only {
            None
        } else {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&index_path)
                .map_err(|e| {
                    StorageError::io(format!(
                        "failed to open flat history index {}: {e}",
                        index_path.display()
                    ))
                })?;
            // Crash recovery: truncate any partial/uncommitted height slots.
            let expected_len = u64::from(head_meta.next_height).saturating_mul(INDEX_ENTRY_BYTES);
            let actual_len = file
                .metadata()
                .map_err(|e| StorageError::io(format!("stat flat history index: {e}")))?
                .len();
            if actual_len > expected_len {
                file.set_len(expected_len).map_err(|e| {
                    StorageError::io(format!("truncate flat history index tail: {e}"))
                })?;
            } else if actual_len < expected_len {
                return Err(StorageError::backend(format!(
                    "flat history index truncated: expected at least {expected_len} bytes for next_height {}, found {actual_len}",
                    head_meta.next_height
                )));
            }
            Some(file)
        };

        Ok(Self {
            dir: dir.to_path_buf(),
            segments,
            read_only,
            index_path,
            meta_path,
            index_reader: OnceLock::new(),
            writer: Mutex::new(HistoryWriterState {
                next_height: head_meta.next_height,
                index_file,
                meta_dirty: false,
            }),
        })
    }

    /// Returns the next contiguous height expected by [`Self::append_block`].
    #[must_use]
    pub fn next_height(&self) -> u32 {
        self.writer.lock().next_height
    }

    /// Appends one block's reverse changeset contiguously and advances the durable cursor.
    pub fn append_block(&self, record: &FlatHistoryRecord, durable: bool) -> StorageResult<()> {
        self.append_blocks_batch(std::slice::from_ref(record), durable)
    }

    /// Appends a contiguous batch of reverse changeset records in one segment write,
    /// one contiguous index write, and one atomic head-metadata update.
    pub fn append_blocks_batch(
        &self,
        records: &[FlatHistoryRecord],
        durable: bool,
    ) -> StorageResult<()> {
        if records.is_empty() {
            return Ok(());
        }
        if self.read_only {
            return Err(StorageError::invalid_operation(
                "cannot append to read-only FlatHistoryStore",
            ));
        }
        let mut writer = self.writer.lock();
        let mut expected = writer.next_height;
        let mut encoded_bufs = Vec::with_capacity(records.len());
        for record in records {
            if record.height != expected {
                return Err(StorageError::invalid_operation(format!(
                    "flat history height {} is not contiguous (expected {expected})",
                    record.height
                )));
            }
            encoded_bufs.push(encode_flat_history_record(record)?);
            expected = expected.checked_add(1).ok_or_else(|| {
                StorageError::invalid_operation("flat history height overflowed u32::MAX")
            })?;
        }
        let prev_head = self.segments.current_head();
        let prev_seg = prev_head.segment_id;
        let slices: Vec<&[u8]> = encoded_bufs.iter().map(Vec::as_slice).collect();
        let (refs, new_head) = self.segments.append_batch(&slices, durable)?;

        let first_height = records[0].height;
        let slot_offset = u64::from(first_height).saturating_mul(INDEX_ENTRY_BYTES);
        let commit_result: StorageResult<()> = (|| {
            let mut idx_buf = Vec::with_capacity(records.len() * StaticFileRef::ENCODED_SIZE);
            for ptr in &refs {
                idx_buf.extend_from_slice(&ptr.encode());
            }
            let index_file = writer.index_file.as_mut().ok_or_else(|| {
                StorageError::invalid_operation(
                    "flat history index handle missing in writable mode",
                )
            })?;
            index_file
                .seek(SeekFrom::Start(slot_offset))
                .map_err(|e| StorageError::io(format!("seek flat history index: {e}")))?;
            index_file
                .write_all(&idx_buf)
                .map_err(|e| StorageError::io(format!("write flat history index: {e}")))?;
            if durable {
                index_file
                    .sync_data()
                    .map_err(|e| StorageError::io(format!("sync flat history index: {e}")))?;
            }

            if durable {
                let meta = HistoryHeadMeta {
                    next_height: expected,
                    static_head: new_head,
                };
                write_head_meta_atomic(&self.meta_path, meta, true)?;
                writer.meta_dirty = false;
            } else {
                writer.meta_dirty = true;
            }
            Ok(())
        })();

        if let Err(err) = commit_result {
            let _ = self.segments.rollback_uncommitted_tail(prev_head);
            if let Some(ref mut index_file) = writer.index_file {
                let _ = index_file.set_len(slot_offset);
            }
            return Err(err);
        }

        // Record rolled-over segment max heights only after index + head metadata
        // commit succeeds, so a rolled-back batch can never leave stale `seg_heights.meta`.
        let mut last_seg = prev_seg;
        for (record, ptr) in records.iter().zip(refs.iter()) {
            if ptr.segment_id > last_seg
                && let Some(prev_max) = record.height.checked_sub(1)
            {
                let _ = self.segments.record_segment_max_height(last_seg, prev_max);
            }
            last_seg = ptr.segment_id;
        }

        self.segments.commit_sealed_segments();
        writer.next_height = expected;
        Ok(())
    }

    /// Durably syncs pending cold segments, index entries, and head metadata to disk.
    pub fn sync_durable(&self) -> StorageResult<()> {
        if self.read_only {
            return Ok(());
        }
        let mut writer = self.writer.lock();
        self.sync_durable_locked(&mut writer)
    }

    fn sync_durable_locked(&self, writer: &mut HistoryWriterState) -> StorageResult<()> {
        self.segments.sync()?;
        if let Some(ref index_file) = writer.index_file {
            index_file
                .sync_data()
                .map_err(|e| StorageError::io(format!("sync flat history index: {e}")))?;
        }
        let meta = HistoryHeadMeta {
            next_height: writer.next_height,
            static_head: self.segments.current_head(),
        };
        write_head_meta_atomic(&self.meta_path, meta, true)?;
        writer.meta_dirty = false;
        Ok(())
    }

    /// Creates a consistent point-in-time checkpoint of `history/` at `target_dir`.
    ///
    /// Captures `(next_height, static_head)` and pins `static_head` under the
    /// writer lock before copying `height_index.dat` strictly up to
    /// `next_height * 16`, checkpointing segments, and durably writing
    /// `history_head.meta`.
    pub fn checkpoint(&self, target_dir: &Path) -> StorageResult<()> {
        let (next_height, static_head, pin) = {
            let mut writer = self.writer.lock();
            if !self.read_only && writer.meta_dirty {
                self.sync_durable_locked(&mut writer)?;
            }
            let head = self.segments.current_head();
            let pin = self.segments.pin_committed_head(head);
            (writer.next_height, head, pin)
        };
        if let Some(parent) = target_dir.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                StorageError::io(format!(
                    "create flat history checkpoint parent {}: {e}",
                    parent.display()
                ))
            })?;
        }
        fs::create_dir(target_dir).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                StorageError::invalid_operation(format!(
                    "flat history checkpoint path {} already exists",
                    target_dir.display()
                ))
            } else {
                StorageError::io(format!(
                    "create flat history checkpoint {}: {e}",
                    target_dir.display()
                ))
            }
        })?;
        let result: StorageResult<()> = (|| {
            let index_bytes = u64::from(next_height).saturating_mul(INDEX_ENTRY_BYTES);
            let dst_index_path = target_dir.join(HEIGHT_INDEX_FILE);
            let mut dst_index = File::create(&dst_index_path).map_err(|e| {
                StorageError::io(format!(
                    "create checkpoint flat history index {}: {e}",
                    dst_index_path.display()
                ))
            })?;
            if index_bytes > 0 {
                let src_index = File::open(&self.index_path).map_err(|e| {
                    StorageError::io(format!(
                        "open flat history index {} for checkpoint: {e}",
                        self.index_path.display()
                    ))
                })?;
                super::copy_prefix_at(&src_index, &mut dst_index, index_bytes).map_err(|e| {
                    StorageError::io(format!("copy flat history index prefix: {e}"))
                })?;
            }
            dst_index.sync_all().map_err(|e| {
                StorageError::io(format!("sync checkpoint flat history index: {e}"))
            })?;
            drop(dst_index);

            self.segments.checkpoint(target_dir, static_head)?;
            drop(pin);

            let dst_meta_path = target_dir.join(HEAD_META_FILE);
            write_head_meta_atomic(
                &dst_meta_path,
                HistoryHeadMeta {
                    next_height,
                    static_head,
                },
                true,
            )?;
            neo_primitives::durable_fs::sync_parent_directory(&dst_meta_path)
                .map_err(|e| StorageError::io(format!("sync flat history checkpoint dir: {e}")))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(target_dir);
        }
        result
    }

    /// Returns the lowest retained cold segment ID after sliding-window pruning.
    #[must_use]
    pub fn pruned_floor(&self) -> u32 {
        self.segments.pruned_floor()
    }

    /// Prunes sealed flat-history segments whose indexed maximum block height is
    /// strictly below `keep_from_height`, returning `(segments_removed, bytes_reclaimed)`.
    pub fn prune_before_height(&self, keep_from_height: u32) -> StorageResult<(usize, u64)> {
        // Hold `writer` across both metadata sync and pruning so a concurrent
        // non-durable commit cannot roll `seg_heights.meta` ahead of on-disk
        // `history_head.meta` between flush and prune.
        let mut writer = self.writer.lock();
        if !self.read_only && writer.meta_dirty {
            self.sync_durable_locked(&mut writer)?;
        }
        self.segments
            .prune_sealed_segments_before_height(keep_from_height)
    }

    fn read_index_slot_exact(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            file.read_exact_at(buf, offset)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut filled = 0usize;
            while filled < buf.len() {
                let n = file.seek_read(&mut buf[filled..], offset + filled as u64)?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "unexpected EOF reading flat history index slot",
                    ));
                }
                filled += n;
            }
            Ok(())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let mut f = file.try_clone()?;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(buf)
        }
    }

    /// Reads and strictly decodes the reverse changeset record at `height`.
    pub fn read_block(&self, height: u32) -> StorageResult<Option<FlatHistoryRecord>> {
        let next = self.writer.lock().next_height;
        if height >= next {
            return Ok(None);
        }
        let file = match self.index_reader.get() {
            Some(file) => file,
            None => {
                if !self.index_path.exists() {
                    return Ok(None);
                }
                let opened = OpenOptions::new()
                    .read(true)
                    .open(&self.index_path)
                    .map_err(|e| {
                        StorageError::io(format!("open flat history index for read: {e}"))
                    })?;
                let _ = self.index_reader.set(opened);
                self.index_reader.get().expect("index_reader initialized")
            }
        };
        let slot_offset = u64::from(height).saturating_mul(INDEX_ENTRY_BYTES);
        let mut raw_ptr = [0u8; StaticFileRef::ENCODED_SIZE];
        Self::read_index_slot_exact(file, slot_offset, &mut raw_ptr)
            .map_err(|e| StorageError::io(format!("read flat history index slot {height}: {e}")))?;
        if raw_ptr == [0u8; StaticFileRef::ENCODED_SIZE] {
            return Ok(None);
        }
        let ptr = StaticFileRef::decode(&raw_ptr).ok_or_else(|| {
            StorageError::serialization(format!("corrupt flat history pointer at height {height}"))
        })?;
        if ptr.segment_id < self.segments.pruned_floor() {
            return Ok(None);
        }
        let record = match self.segments.with_payload(ptr, decode_flat_history_record) {
            Ok(decoded) => decoded?,
            Err(StorageError::KeyNotFound { .. })
                if ptr.segment_id < self.segments.pruned_floor() =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        if record.height != height {
            return Err(StorageError::serialization(format!(
                "flat history record height mismatch: slot {height} holds height {}",
                record.height
            )));
        }
        Ok(Some(record))
    }

    /// Collects ordered reverse deltas to roll state from `from_height` down to
    /// `target_height` inclusive, failing closed on any missing record or broken
    /// `(prev_root, new_root)` hash link.
    pub fn collect_rollback_ops(
        &self,
        from_height: u32,
        target_height: u32,
        expected_tip_root: [u8; 32],
    ) -> StorageResult<([u8; 32], Vec<(Vec<u8>, Option<Vec<u8>>)>)> {
        if target_height > from_height {
            return Err(StorageError::invalid_operation(format!(
                "flat history target height {target_height} exceeds from height {from_height}"
            )));
        }
        if target_height == from_height {
            return Ok((expected_tip_root, Vec::new()));
        }
        // Deduplicate reverse deltas while walking backward (last-write-wins in
        // reverse order keeps each key's earliest pre-image, so hot keys are
        // applied to the trie at most once) and bound total unique ops & bytes
        // to protect RPC workers from CPU/RAM exhaustion.
        const MAX_ROLLBACK_UNIQUE_OPS: usize = 250_000;
        const MAX_ROLLBACK_BYTES: usize = 64 * 1024 * 1024;
        let mut expected_root = expected_tip_root;
        let mut dedup: std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>> =
            std::collections::BTreeMap::new();
        let mut total_bytes: usize = 0;
        let mut height = from_height;
        while height > target_height {
            let record = self.read_block(height)?.ok_or_else(|| {
                StorageError::backend(format!(
                    "missing flat history record at height {height} while rolling back to {target_height}"
                ))
            })?;
            if record.new_root != expected_root {
                return Err(StorageError::serialization(format!(
                    "flat history root chain broken at height {height}"
                )));
            }
            for (k, v) in record.reverse_changes {
                let new_val_len = v.as_ref().map_or(0, Vec::len);
                if let Some(prev) = dedup.get_mut(&k) {
                    let old_val_len = prev.as_ref().map_or(0, Vec::len);
                    total_bytes = total_bytes
                        .saturating_sub(old_val_len)
                        .saturating_add(new_val_len);
                    *prev = v;
                } else {
                    if dedup.len() >= MAX_ROLLBACK_UNIQUE_OPS {
                        return Err(StorageError::invalid_operation(
                            "flat history rollback exceeded maximum unique key limit",
                        ));
                    }
                    total_bytes = total_bytes
                        .saturating_add(k.len())
                        .saturating_add(new_val_len);
                    dedup.insert(k, v);
                }
                if total_bytes > MAX_ROLLBACK_BYTES {
                    return Err(StorageError::invalid_operation(
                        "flat history rollback exceeded maximum memory budget",
                    ));
                }
            }
            expected_root = record.prev_root;
            height -= 1;
        }
        let ops: Vec<(Vec<u8>, Option<Vec<u8>>)> = dedup.into_iter().collect();
        Ok((expected_root, ops))
    }

    /// Returns approximate total disk usage across segment, index, and metadata files.
    #[must_use]
    pub fn disk_usage_bytes(&self) -> u64 {
        let index_bytes = fs::metadata(&self.index_path).map_or(0, |m| m.len());
        let meta_bytes = fs::metadata(&self.meta_path).map_or(0, |m| m.len());
        self.segments
            .disk_usage_bytes()
            .saturating_add(index_bytes)
            .saturating_add(meta_bytes)
    }
}

impl Drop for FlatHistoryStore {
    fn drop(&mut self) {
        if self.read_only {
            return;
        }
        let mut writer = self.writer.lock();
        if writer.meta_dirty {
            // Flush segments and index before publishing `history_head.meta` so
            // metadata can never advance ahead of unsynced segment/index bytes.
            if self.segments.sync().is_ok()
                && writer
                    .index_file
                    .as_ref()
                    .is_none_or(|file| file.sync_data().is_ok())
            {
                let meta = HistoryHeadMeta {
                    next_height: writer.next_height,
                    static_head: self.segments.current_head(),
                };
                let _ = write_head_meta_atomic(&self.meta_path, meta, true);
                writer.meta_dirty = false;
            }
        }
    }
}

fn write_head_meta_atomic(path: &Path, meta: HistoryHeadMeta, durable: bool) -> StorageResult<()> {
    let tmp = path.with_extension("meta.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .map_err(|e| StorageError::io(format!("create temp flat history meta: {e}")))?;
    file.write_all(&meta.encode())
        .map_err(|e| StorageError::io(format!("write temp flat history meta: {e}")))?;
    if durable {
        file.sync_all()
            .map_err(|e| StorageError::io(format!("sync temp flat history meta: {e}")))?;
    }
    drop(file);
    neo_primitives::durable_fs::replace_file_durable(&tmp, path)
        .map_err(|e| StorageError::io(format!("commit flat history meta rename: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    #[test]
    fn flat_history_roundtrip_chain_rollback_and_crash_tail_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = StaticFileConfig {
            segment_max_bytes: 256,
            verify_checksums_on_read: true,
        };
        let store = FlatHistoryStore::open(dir.path(), cfg, false).expect("open");
        assert_eq!(store.next_height(), 0);

        for h in 0..6u32 {
            let rec = FlatHistoryRecord {
                height: h,
                prev_root: root(h as u8),
                new_root: root((h + 1) as u8),
                reverse_changes: vec![
                    (vec![0x01, h as u8], None),
                    (
                        vec![0x02],
                        if h == 0 { None } else { Some(vec![h as u8; 8]) },
                    ),
                ],
            };
            store.append_block(&rec, true).expect("append");
        }
        assert_eq!(store.next_height(), 6);
        assert!(store.disk_usage_bytes() > 0);

        // Non-contiguous height must fail closed.
        let bad = FlatHistoryRecord {
            height: 8,
            prev_root: root(6),
            new_root: root(7),
            reverse_changes: Vec::new(),
        };
        assert!(store.append_block(&bad, true).is_err());

        // Rollback from height 5 back to height 2 collects heights 5, 4, 3 in reverse order,
        // deduplicated deterministically by sorted key (keeping earliest pre-image per key).
        let (target_root, ops) = store
            .collect_rollback_ops(5, 2, root(6))
            .expect("collect rollback");
        assert_eq!(target_root, root(3));
        assert_eq!(ops.len(), 4);
        assert_eq!(ops[0], (vec![0x01, 3], None));
        assert_eq!(ops[1], (vec![0x01, 4], None));
        assert_eq!(ops[2], (vec![0x01, 5], None));
        assert_eq!(ops[3], (vec![0x02], Some(vec![3; 8])));

        // Mismatched tip root must fail closed.
        assert!(store.collect_rollback_ops(5, 2, root(99)).is_err());

        // Simulate uncommitted trailing garbage in height_index.dat before reopen.
        let mut idx = OpenOptions::new()
            .append(true)
            .open(dir.path().join(HEIGHT_INDEX_FILE))
            .expect("open index");
        idx.write_all(&[0xAA; 11]).expect("append garbage");
        drop(idx);
        drop(store);

        let reopened = FlatHistoryStore::open(dir.path(), cfg, false).expect("reopen");
        assert_eq!(reopened.next_height(), 6);
        let r3 = reopened.read_block(3).expect("read h3").expect("present");
        assert_eq!(r3.prev_root, root(3));
        assert_eq!(r3.new_root, root(4));
        assert!(reopened.read_block(6).expect("read h6").is_none());
    }

    #[test]
    fn flat_history_decoder_rejects_corrupt_records() {
        assert!(decode_flat_history_record(&[]).is_err());
        let rec = FlatHistoryRecord {
            height: 7,
            prev_root: root(1),
            new_root: root(2),
            reverse_changes: vec![(vec![0xAA], Some(vec![0xBB; 3]))],
        };
        let mut encoded = encode_flat_history_record(&rec).expect("encode");
        // Bad version.
        let mut bad_ver = encoded.clone();
        bad_ver[0] = 9;
        assert!(decode_flat_history_record(&bad_ver).is_err());
        // Trailing byte.
        encoded.push(0);
        assert!(decode_flat_history_record(&encoded).is_err());
    }

    #[test]
    fn flat_history_height_gated_pruning_reclaims_old_segments_and_keeps_recent_tail() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = StaticFileConfig {
            segment_max_bytes: 200,
            verify_checksums_on_read: true,
        };
        let store = FlatHistoryStore::open(dir.path(), cfg, false).expect("open");
        for h in 0..8u32 {
            let rec = FlatHistoryRecord {
                height: h,
                prev_root: root(h as u8),
                new_root: root((h + 1) as u8),
                reverse_changes: vec![(vec![0x10, h as u8], Some(vec![h as u8; 40]))],
            };
            store.append_block(&rec, true).expect("append");
        }
        assert!(store.segments.active_segment_id() >= 3);
        let bytes_before = store.disk_usage_bytes();
        let (pruned, reclaimed) = store.prune_before_height(5).expect("prune");
        assert!(pruned > 0, "expected at least one sealed segment pruned");
        assert!(reclaimed > 0);
        assert!(store.disk_usage_bytes() < bytes_before);
        // Pruned height 0 must return None cleanly; recent tail 5..=7 stays intact.
        assert!(store.read_block(0).expect("read pruned h0").is_none());
        for h in 5..=7u32 {
            assert_eq!(
                store
                    .read_block(h)
                    .expect("read kept")
                    .expect("present")
                    .height,
                h
            );
        }
    }

    #[test]
    fn flat_history_non_durable_batch_defers_meta_until_sync_or_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = StaticFileConfig {
            segment_max_bytes: 1024,
            verify_checksums_on_read: true,
        };
        let meta_path = dir.path().join(HEAD_META_FILE);
        let store = FlatHistoryStore::open(dir.path(), cfg, false).expect("open");

        let recs: Vec<FlatHistoryRecord> = (0..4u32)
            .map(|h| FlatHistoryRecord {
                height: h,
                prev_root: root(h as u8),
                new_root: root((h + 1) as u8),
                reverse_changes: vec![(vec![0x20, h as u8], Some(vec![h as u8; 8]))],
            })
            .collect();
        store
            .append_blocks_batch(&recs, false)
            .expect("non-durable batch");
        assert!(
            !meta_path.exists(),
            "non-durable append must defer head meta rename"
        );
        assert_eq!(store.next_height(), 4);

        store.sync_durable().expect("sync durable");
        assert!(meta_path.exists(), "sync_durable must persist head meta");

        // Append one more non-durable record and rely on Drop to flush head meta.
        let last = FlatHistoryRecord {
            height: 4,
            prev_root: root(4),
            new_root: root(5),
            reverse_changes: vec![(vec![0x20, 4], None)],
        };
        store.append_block(&last, false).expect("non-durable tail");
        drop(store);

        let reopened = FlatHistoryStore::open(dir.path(), cfg, false).expect("reopen");
        assert_eq!(reopened.next_height(), 5);
        assert!(reopened.read_block(4).expect("read h4").is_some());
    }

    #[test]
    fn test_flat_history_checkpoint_consistent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ckpt = tempfile::tempdir().expect("ckpt");
        let ckpt_dir = ckpt.path().join("history");
        let cfg = StaticFileConfig {
            segment_max_bytes: 256,
            verify_checksums_on_read: true,
        };
        let store = FlatHistoryStore::open(dir.path(), cfg, false).expect("open");
        let recs: Vec<FlatHistoryRecord> = (0..3u32)
            .map(|h| FlatHistoryRecord {
                height: h,
                prev_root: root(h as u8),
                new_root: root((h + 1) as u8),
                reverse_changes: vec![(vec![0x30, h as u8], Some(vec![h as u8; 16]))],
            })
            .collect();
        store.append_blocks_batch(&recs, false).expect("append");
        store.checkpoint(&ckpt_dir).expect("checkpoint");
        let err = store
            .checkpoint(&ckpt_dir)
            .expect_err("existing flat history checkpoint must fail");
        assert!(
            matches!(err, StorageError::InvalidOperation { .. }),
            "got {err:?}"
        );
        let reopened = FlatHistoryStore::open(&ckpt_dir, cfg, false).expect("reopen ckpt");
        assert_eq!(reopened.next_height(), 3);
        assert!(reopened.read_block(2).expect("read h2").is_some());
    }
}
