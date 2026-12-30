//! Non-blocking asynchronous Stage-B MPT state-root pipeline (`v0.27` Phase 1C).
//!
//! Neo N3 block headers do **not** embed the block's `StateRoot` — state roots
//! are signed and broadcast asynchronously by state validators via
//! `ExtensiblePayload`. [`AsyncStateRootPipeline`] exploits this protocol
//! property to decouple:
//!
//! - **Stage A (Block Execution & Plain-State Commit)**: commits contract plain
//!   state and (optionally) a compact crash-recovery changeset journal under
//!   [`PREFIX_PENDING_CHANGESET`] (`0xf5`), then enqueues the block's changeset
//!   onto a bounded channel without waiting for MPT hashing or trie I/O.
//! - **Stage B (Dedicated Background MPT Worker)**: exclusively owns the warm
//!   `Trie` / `PathTrie` root and `MptScratch` (zero lock contention with Stage A),
//!   drains queued blocks in batches, computes canonical `StateRoot`s (either
//!   every height or with catch-up prefix folding), and commits all trie updates,
//!   state-root records, `PREFIX_LOCAL_ROOT_INDEX`, and journal deletions in a
//!   single atomic store transaction.
//! - **Synchronization Barrier**: RPC (`getstateroot` / `getproof`), state
//!   validator signing, and clean shutdown synchronize via
//!   [`AsyncStateRootPipeline::wait_until_height`] (lock-free atomic fast path
//!   when caught up; `Condvar` wait when Stage B is still draining).

use crate::state_service::commit_handlers::{
    PREFIX_TRIE_NODE, STATE_ROOT_STORAGE_ID, StateServiceError, TrieNodeStore,
    deserialize_state_root_record, read_state_root_record, serialize_state_root_record,
    state_root_record_key, state_root_record_raw_key,
};
use crate::state_service::services::StateStoreService;
use crate::state_service::state_root::{CURRENT_VERSION, StateRoot};
use crate::state_service::store::{PREFIX_LOCAL_ROOT_INDEX, lightweight_store_cache};
use crate::state_service::undo_ring::StateUndoRing;
use neo_mpt::{GlobalNodeCache, MptScratch, MptStoreSnapshot, Node, PathTrie, Trie, node_key};
use neo_primitives::UInt256;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, Store, StoreCache};
use neo_storage::types::{StorageItem, StorageKey};
use parking_lot::{Condvar, Mutex};
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

/// Key prefix for Stage-A durable pending changeset journal records (`0xf5 || height_be(4)`).
pub const PREFIX_PENDING_CHANGESET: u8 = 0xf5;

/// Default bounded Stage-A -> Stage-B queue capacity (blocks).
pub const DEFAULT_ASYNC_QUEUE_CAPACITY: usize = 4_096;

/// Default maximum queued blocks drained into a single Stage-B atomic commit.
pub const DEFAULT_ASYNC_MAX_BATCH_SIZE: usize = 2_048;

/// Default bounded pending-changeset memory cap between Stage A and Stage B (256 MiB).
pub const DEFAULT_ASYNC_MAX_QUEUED_BYTES: usize = 256 * 1024 * 1024;

const ASYNC_NODE_CACHE_CAPACITY: usize = 262_144;
const MAX_JOURNAL_ENTRIES: usize = 1_000_000;
const MAX_JOURNAL_ENTRY_BYTES: usize = 16 * 1024 * 1024;

/// Configuration for [`AsyncStateRootPipeline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncStateRootConfig {
    /// `true`: archive hash-addressed MPT (`0xf0`, historical proofs at every height).
    /// `false`: pruned path-addressed MPT (`0xf1`, in-place updates, bounded disk).
    pub full_state: bool,
    /// Bounded channel capacity between Stage A and Stage B.
    pub queue_capacity: usize,
    /// Maximum total estimated bytes of queued changesets before Stage A waits.
    ///
    /// A single block larger than this limit is still admitted once the queue
    /// is empty so progress never deadlocks.
    pub max_queued_bytes: usize,
    /// Maximum blocks drained into one Stage-B physical store transaction.
    pub max_batch_size: usize,
    /// When `false` (default), computes and persists the exact canonical `StateRoot(h)`
    /// for every queued block height `h`.
    /// When `true` (catch-up fast sync), folds consecutive queued blocks' changesets
    /// via last-write-wins before updating the MPT once for the batch tip height.
    pub fold_batch_roots: bool,
    /// When `true`, Stage B deletes matching `PREFIX_PENDING_CHANGESET || h` journal
    /// entries atomically with each committed block and startup replays any leftover
    /// journal entries above `local_root_index`.
    pub journal_changesets: bool,
}

impl Default for AsyncStateRootConfig {
    fn default() -> Self {
        Self {
            full_state: false,
            queue_capacity: DEFAULT_ASYNC_QUEUE_CAPACITY,
            max_queued_bytes: DEFAULT_ASYNC_MAX_QUEUED_BYTES,
            max_batch_size: DEFAULT_ASYNC_MAX_BATCH_SIZE,
            fold_batch_roots: false,
            journal_changesets: true,
        }
    }
}

/// Estimates the heap footprint of a changeset for byte-bounded backpressure.
#[inline]
fn estimate_changeset_bytes(changeset: &[(Vec<u8>, Option<Vec<u8>>)]) -> u64 {
    changeset.iter().fold(0u64, |acc, (k, v)| {
        let entry = (k.len() as u64)
            .saturating_add(v.as_ref().map_or(0, |b| b.len() as u64))
            .saturating_add(32);
        acc.saturating_add(entry)
    })
}

/// One block's (or folded empty-block span's) contract-storage changeset handed from Stage A to Stage B.
#[derive(Debug, Clone)]
pub struct AsyncBlockWork {
    /// First block height represented by this work item (`== height` for single blocks).
    pub span_start_height: u32,
    /// Last (inclusive) block height represented by this work item (`>= span_start_height`).
    pub height: u32,
    /// Block hash of `height` (for diagnostics and downstream observers).
    pub block_hash: UInt256,
    /// Contract storage changes (excluding Ledger `-4` and StateService `i32::MIN`).
    /// `Some(bytes)` = upsert, `None` = delete.
    pub changeset: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Optional pre-Stage-A reverse deltas for pruned-mode (`full_state = false`)
    /// `StateUndoRing` population. `None` clears the undo ring after commit.
    pub reverse_changes: Option<Vec<(Vec<u8>, Option<Vec<u8>>)>>,
    /// `true` when Stage A wrote a `0xf5` crash-recovery journal row that Stage B
    /// must delete atomically upon commit.
    pub journaled: bool,
}

/// Observation-only telemetry for [`AsyncStateRootPipeline`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AsyncStateRootStats {
    /// Highest height accepted by [`AsyncStateRootPipeline::submit`].
    pub submitted_height: Option<u32>,
    /// Highest height durably committed by Stage B.
    pub computed_height: Option<u32>,
    /// Approximate number of blocks currently waiting in the Stage-B queue.
    pub queued_blocks: usize,
    /// Estimated total bytes of changesets currently waiting in the Stage-B queue.
    pub queued_bytes: usize,
    /// Total atomic Stage-B commit batches completed.
    pub batches_committed: u64,
    /// Total blocks processed by Stage B.
    pub blocks_processed: u64,
    /// Total redundant key mutations eliminated by catch-up batch prefix folding.
    pub keys_folded_away: u64,
    /// Most recently committed MPT root hash.
    pub last_root_hash: Option<UInt256>,
}

#[inline]
const fn encode_opt_u32(val: Option<u32>) -> u64 {
    match val {
        Some(v) => v as u64 + 1,
        None => 0,
    }
}

#[inline]
fn decode_opt_u32(raw: u64) -> Option<u32> {
    raw.checked_sub(1).and_then(|v| u32::try_from(v).ok())
}

/// Builds the storage key `[i32::MIN, 0xf5, height_be]` for a pending changeset journal record.
#[must_use]
pub fn pending_changeset_key(height: u32) -> StorageKey {
    StorageKey::create_with_uint32(STATE_ROOT_STORAGE_ID, PREFIX_PENDING_CHANGESET, height)
}

/// Builds the storage key `[i32::MIN, 0xf5, start_be]` for a single block, or
/// `[i32::MIN, 0xf5, start_be, end_be]` for a folded span `start < end`.
#[must_use]
pub fn pending_changeset_span_key(start: u32, end: u32) -> StorageKey {
    if start == end {
        return pending_changeset_key(start);
    }
    let mut key = [0u8; 9];
    key[0] = PREFIX_PENDING_CHANGESET;
    key[1..5].copy_from_slice(&start.to_be_bytes());
    key[5..9].copy_from_slice(&end.to_be_bytes());
    StorageKey::new(STATE_ROOT_STORAGE_ID, key.to_vec())
}

/// Builds the raw serialized key for a single-block or folded-span `0xf5` journal record.
#[must_use]
pub fn pending_changeset_span_raw_key(start: u32, end: u32) -> Vec<u8> {
    if start == end {
        return pending_changeset_raw_key(start).to_vec();
    }
    let mut raw = Vec::with_capacity(13);
    raw.extend_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
    raw.push(PREFIX_PENDING_CHANGESET);
    raw.extend_from_slice(&start.to_be_bytes());
    raw.extend_from_slice(&end.to_be_bytes());
    debug_assert_eq!(
        raw.as_slice(),
        pending_changeset_span_key(start, end).to_array().as_slice()
    );
    raw
}

/// Builds the fixed 9-byte raw serialized key `[i32::MIN_LE, 0xf5, height_be]` for a
/// pending changeset journal record without heap allocation.
#[inline]
#[must_use]
pub fn pending_changeset_raw_key(height: u32) -> [u8; 9] {
    let mut raw = [0u8; 9];
    raw[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
    raw[4] = PREFIX_PENDING_CHANGESET;
    raw[5..9].copy_from_slice(&height.to_be_bytes());
    debug_assert_eq!(
        &raw[..],
        pending_changeset_key(height).to_array().as_slice()
    );
    raw
}

/// Encodes a changeset into the compact journal wire format.
///
/// Rejects payloads whose count or element sizes exceed `u32::MAX` or the
/// bounded journal decode limits.
pub fn encode_changeset_journal(
    changes: &[(Vec<u8>, Option<Vec<u8>>)],
) -> Result<Vec<u8>, StateServiceError> {
    if changes.len() > MAX_JOURNAL_ENTRIES {
        return Err(StateServiceError::new(format!(
            "changeset journal count {} exceeds limit {MAX_JOURNAL_ENTRIES}",
            changes.len()
        )));
    }
    let count = u32::try_from(changes.len())
        .map_err(|_| StateServiceError::new("changeset journal count overflows u32"))?;
    let mut approx_bytes = 4usize;
    for (k, v) in changes {
        if k.len() > MAX_JOURNAL_ENTRY_BYTES {
            return Err(StateServiceError::new(
                "changeset journal key exceeds limit",
            ));
        }
        if v.as_ref()
            .is_some_and(|b| b.len() > MAX_JOURNAL_ENTRY_BYTES)
        {
            return Err(StateServiceError::new(
                "changeset journal value exceeds limit",
            ));
        }
        approx_bytes = approx_bytes
            .saturating_add(5)
            .saturating_add(k.len())
            .saturating_add(v.as_ref().map_or(0, |b| 4 + b.len()));
    }
    let mut out = Vec::with_capacity(approx_bytes);
    out.extend_from_slice(&count.to_le_bytes());
    for (key, value) in changes {
        let klen = u32::try_from(key.len())
            .map_err(|_| StateServiceError::new("changeset journal key length overflows u32"))?;
        out.extend_from_slice(&klen.to_le_bytes());
        out.extend_from_slice(key);
        match value {
            Some(bytes) => {
                let vlen = u32::try_from(bytes.len()).map_err(|_| {
                    StateServiceError::new("changeset journal value length overflows u32")
                })?;
                out.push(1);
                out.extend_from_slice(&vlen.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            None => {
                out.push(0);
            }
        }
    }
    Ok(out)
}

/// Strictly decodes a journal payload written by [`encode_changeset_journal`].
pub fn decode_changeset_journal(
    bytes: &[u8],
) -> Result<Vec<(Vec<u8>, Option<Vec<u8>>)>, StateServiceError> {
    if bytes.len() < 4 {
        return Err(StateServiceError::new("truncated changeset journal header"));
    }
    let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if count > MAX_JOURNAL_ENTRIES {
        return Err(StateServiceError::new(format!(
            "changeset journal count {count} exceeds limit"
        )));
    }
    let mut offset = 4usize;
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let header_end = offset
            .checked_add(4)
            .ok_or_else(|| StateServiceError::new("journal offset overflow"))?;
        if header_end > bytes.len() {
            return Err(StateServiceError::new("truncated journal key length"));
        }
        let klen = u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        offset = header_end;
        let key_end = offset
            .checked_add(klen)
            .ok_or_else(|| StateServiceError::new("journal key offset overflow"))?;
        let tag_end = key_end
            .checked_add(1)
            .ok_or_else(|| StateServiceError::new("journal tag offset overflow"))?;
        if klen > MAX_JOURNAL_ENTRY_BYTES || tag_end > bytes.len() {
            return Err(StateServiceError::new("corrupt journal key payload"));
        }
        let key = bytes[offset..key_end].to_vec();
        let tag = bytes[key_end];
        offset = tag_end;
        let value = match tag {
            0 => None,
            1 => {
                let vlen_end = offset.checked_add(4).ok_or_else(|| {
                    StateServiceError::new("journal value length offset overflow")
                })?;
                if vlen_end > bytes.len() {
                    return Err(StateServiceError::new("truncated journal value length"));
                }
                let vlen = u32::from_le_bytes([
                    bytes[offset],
                    bytes[offset + 1],
                    bytes[offset + 2],
                    bytes[offset + 3],
                ]) as usize;
                offset = vlen_end;
                let val_end = offset
                    .checked_add(vlen)
                    .ok_or_else(|| StateServiceError::new("journal value offset overflow"))?;
                if vlen > MAX_JOURNAL_ENTRY_BYTES || val_end > bytes.len() {
                    return Err(StateServiceError::new("corrupt journal value payload"));
                }
                let val = bytes[offset..val_end].to_vec();
                offset = val_end;
                Some(val)
            }
            other => {
                return Err(StateServiceError::new(format!(
                    "invalid changeset journal tag byte {other:#04x}"
                )));
            }
        };
        out.push((key, value));
    }
    if offset != bytes.len() {
        return Err(StateServiceError::new(
            "trailing bytes in changeset journal record",
        ));
    }
    Ok(out)
}

fn stage_b_rayon_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|idx| format!("neo-mpt-stage-b-hash-{idx}"))
            .build()
            .ok()
    })
    .as_ref()
}

struct PipelineShared {
    computed_height: AtomicU64,
    submitted_height: AtomicU64,
    queued_blocks: AtomicU64,
    batches_committed: AtomicU64,
    blocks_processed: AtomicU64,
    keys_folded_away: AtomicU64,
    warm_root_nodes: AtomicU64,
    warm_root_bytes: AtomicU64,
    state: Mutex<PipelineGateState>,
    condvar: Condvar,
}

#[derive(Default)]
struct PipelineGateState {
    computed_height: Option<u32>,
    last_root_hash: Option<UInt256>,
    queued_bytes: u64,
    failed_error: Option<StateServiceError>,
    closed: bool,
}

impl PipelineShared {
    fn new(initial_height: Option<u32>, initial_root: Option<UInt256>) -> Self {
        Self {
            computed_height: AtomicU64::new(encode_opt_u32(initial_height)),
            submitted_height: AtomicU64::new(encode_opt_u32(initial_height)),
            queued_blocks: AtomicU64::new(0),
            batches_committed: AtomicU64::new(0),
            blocks_processed: AtomicU64::new(0),
            keys_folded_away: AtomicU64::new(0),
            warm_root_nodes: AtomicU64::new(0),
            warm_root_bytes: AtomicU64::new(0),
            state: Mutex::new(PipelineGateState {
                computed_height: initial_height,
                last_root_hash: initial_root,
                queued_bytes: 0,
                failed_error: None,
                closed: false,
            }),
            condvar: Condvar::new(),
        }
    }

    fn record_batch_committed(
        &self,
        new_height: u32,
        new_root: UInt256,
        blocks_in_batch: u64,
        bytes_in_batch: u64,
        folded_away: u64,
    ) {
        self.batches_committed.fetch_add(1, Ordering::Relaxed);
        self.blocks_processed
            .fetch_add(blocks_in_batch, Ordering::Relaxed);
        if folded_away > 0 {
            self.keys_folded_away
                .fetch_add(folded_away, Ordering::Relaxed);
        }
        let mut guard = self.state.lock();
        guard.queued_bytes = guard.queued_bytes.saturating_sub(bytes_in_batch);
        guard.computed_height = Some(
            guard
                .computed_height
                .map_or(new_height, |cur| cur.max(new_height)),
        );
        guard.last_root_hash = Some(new_root);
        self.computed_height
            .fetch_max(encode_opt_u32(Some(new_height)), Ordering::Release);
        self.condvar.notify_all();
    }

    fn record_failure(&self, err: StateServiceError) {
        let mut guard = self.state.lock();
        guard.queued_bytes = 0;
        if guard.failed_error.is_none() {
            guard.failed_error = Some(err);
        }
        guard.closed = true;
        self.condvar.notify_all();
    }

    fn mark_closed(&self) {
        let mut guard = self.state.lock();
        guard.queued_bytes = 0;
        guard.closed = true;
        self.condvar.notify_all();
    }
}

struct StageBWorker {
    store: Arc<dyn Store>,
    state_store: Option<Arc<dyn StateStoreService>>,
    config: AsyncStateRootConfig,
    expected_next_height: u32,
    recovered_horizon: Option<u32>,
    current_root: Option<UInt256>,
    current_root_node: Option<Node>,
    node_cache: Option<Arc<GlobalNodeCache>>,
    scratch: MptScratch,
    blocks_since_dehydration: usize,
    has_measured_warm_root: bool,
    undo_ring: Option<Arc<StateUndoRing>>,
    flat_history: Option<Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>>,
    on_flat_history_detach: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Snapshot-backed MPT node adapter used strictly on the Stage-B worker thread.
struct WorkerTrieStore<'a> {
    snapshot: &'a PersistenceDataCache,
}

impl MptStoreSnapshot for WorkerTrieStore<'_> {
    fn try_get(&self, key: &[u8]) -> neo_mpt::MptResult<Option<Vec<u8>>> {
        let storage_key = TrieNodeStore::namespaced_key(key);
        Ok(self
            .snapshot
            .try_get_uncached(&storage_key)
            .map(StorageItem::into_bytes))
    }

    fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> neo_mpt::MptResult<bool> {
        let storage_key = TrieNodeStore::namespaced_key(key);
        Ok(self
            .snapshot
            .with_value_bytes_unobserved(&storage_key, |bytes| {
                visitor(bytes);
            })
            .is_some())
    }

    fn with_node_bytes(
        &self,
        prefix: u8,
        hash: &UInt256,
        visitor: &mut dyn FnMut(&[u8]),
    ) -> neo_mpt::MptResult<bool> {
        let storage_key = TrieNodeStore::namespaced_node_key(prefix, hash);
        Ok(self
            .snapshot
            .with_value_bytes_unobserved(&storage_key, |bytes| {
                visitor(bytes);
            })
            .is_some())
    }

    fn try_get_node(&self, prefix: u8, hash: &UInt256) -> neo_mpt::MptResult<Option<Vec<u8>>> {
        let storage_key = TrieNodeStore::namespaced_node_key(prefix, hash);
        Ok(self
            .snapshot
            .try_get_uncached(&storage_key)
            .map(StorageItem::into_bytes))
    }

    fn try_multi_get_nodes(
        &self,
        prefix: u8,
        hashes: &[UInt256],
    ) -> neo_mpt::MptResult<Vec<Option<Vec<u8>>>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        const RAW_NODE_KEY_LEN: usize = 4 + 1 + 1 + 32;
        let mut flat = Vec::with_capacity(hashes.len() * RAW_NODE_KEY_LEN);
        for hash in hashes {
            flat.extend_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
            flat.push(PREFIX_TRIE_NODE);
            flat.push(prefix);
            flat.extend_from_slice(hash.as_ref());
        }
        let raw_slices: Vec<&[u8]> = flat
            .as_chunks::<RAW_NODE_KEY_LEN>()
            .0
            .iter()
            .map(<[u8; RAW_NODE_KEY_LEN]>::as_slice)
            .collect();
        if let Some(results) = self
            .snapshot
            .try_multi_get_raw_uncached_for_state_root(&raw_slices)
        {
            return Ok(results);
        }
        let keys: Vec<StorageKey> = hashes
            .iter()
            .map(|h| TrieNodeStore::namespaced_node_key(prefix, h))
            .collect();
        Ok(self
            .snapshot
            .try_multi_get_uncached(&keys)
            .into_iter()
            .map(|item| item.map(StorageItem::into_bytes))
            .collect())
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> neo_mpt::MptResult<()> {
        let storage_key = TrieNodeStore::namespaced_key(&key);
        let item = StorageItem::from_bytes(value);
        let res = if self.snapshot.try_get_uncached(&storage_key).is_some() {
            self.snapshot.try_update(storage_key, item)
        } else {
            self.snapshot.try_add(storage_key, item)
        };
        res.map_err(|e| neo_mpt::MptError::storage(e.to_string()))
    }

    fn put_full_state_nodes_encoded(
        &self,
        prefix: u8,
        nodes: &neo_mpt::MptEncodedNodes,
    ) -> neo_mpt::MptResult<()> {
        let id_bytes = STATE_ROOT_STORAGE_ID.to_le_bytes();
        let key_prefix = [
            id_bytes[0],
            id_bytes[1],
            id_bytes[2],
            id_bytes[3],
            PREFIX_TRIE_NODE,
            prefix,
        ];
        self.snapshot
            .stage_bulk_raw_prefixed_nodes(
                &key_prefix,
                nodes.total_value_bytes(),
                nodes.iter().map(|(h, v)| (h.as_ref().as_slice(), v)),
            )
            .map_err(|e| neo_mpt::MptError::storage(e.to_string()))
    }

    fn put_path_nodes_encoded(
        &self,
        nodes: &neo_mpt::MptEncodedPathNodes,
    ) -> neo_mpt::MptResult<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        let id_bytes = STATE_ROOT_STORAGE_ID.to_le_bytes();
        let key_prefix = [
            id_bytes[0],
            id_bytes[1],
            id_bytes[2],
            id_bytes[3],
            PREFIX_TRIE_NODE,
        ];
        self.snapshot
            .stage_bulk_raw_prefixed_nodes(&key_prefix, nodes.total_bytes(), nodes.iter())
            .map_err(|e| neo_mpt::MptError::storage(format!("failed to stage path MPT nodes: {e}")))
    }

    fn delete(&self, key: Vec<u8>) -> neo_mpt::MptResult<()> {
        let storage_key = TrieNodeStore::namespaced_key(&key);
        // Stage-B always writes into a fresh root StoreCache, and MDBX ignores
        // `MDBX_NOTFOUND` on `mdbx_del`; bypass 2 redundant MDBX point reads.
        self.snapshot
            .delete_unchecked(storage_key)
            .map_err(|e| neo_mpt::MptError::storage(e.to_string()))?;
        Ok(())
    }

    fn verify_path_node_hash_on_load(&self) -> bool {
        // Stage-B reads trusted local MDBX `0xf1` path nodes; skipping
        // redundant SHA-256 re-hashing on every cold load avoids wasted CPU.
        false
    }
}

impl StageBWorker {
    fn detach_flat_history(&mut self) {
        self.flat_history = None;
        if let Some(ref cb) = self.on_flat_history_detach {
            cb();
        }
    }

    fn recover_and_init(
        store: Arc<dyn Store>,
        state_store: Option<Arc<dyn StateStoreService>>,
        config: AsyncStateRootConfig,
        undo_ring: Option<Arc<StateUndoRing>>,
        flat_history: Option<
            Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>,
        >,
        shared_node_cache: Option<Arc<GlobalNodeCache>>,
        on_flat_history_detach: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<(Self, Option<u32>, Option<UInt256>), StateServiceError> {
        let cache = lightweight_store_cache(Arc::clone(&store), true);
        let recovered_horizon =
            crate::state_service::StateServiceCommitHandlers::scan_highest_persisted_root_index(
                &cache,
            );
        let recovered_height =
            crate::state_service::StateServiceCommitHandlers::recoverable_local_root_index_from_cache(
                &cache,
            )?;
        let recovered_root = if let Some(h) = recovered_height {
            let rec = read_state_root_record(&cache, h)
                .map_err(StateServiceError::new)?
                .ok_or_else(|| {
                    StateServiceError::new(format!(
                        "async MPT recovery: local cursor names height {h} but record is missing"
                    ))
                })?;
            if rec.version != CURRENT_VERSION {
                return Err(StateServiceError::new(format!(
                    "async MPT recovery: unsupported state root version {} at height {h}",
                    rec.version
                )));
            }
            verify_root_node_present(&cache, config.full_state, rec.root_hash, h)?;
            Some(rec.root_hash)
        } else {
            None
        };

        let node_cache = shared_node_cache.or_else(|| {
            Some(Arc::new(GlobalNodeCache::with_capacity(
                NonZeroUsize::new(ASYNC_NODE_CACHE_CAPACITY).expect("nonzero cache cap"),
            )))
        });

        let expected_next_height = match recovered_height {
            Some(h) => h.checked_add(1).ok_or_else(|| {
                StateServiceError::new("async MPT recovery: local cursor reached u32::MAX")
            })?,
            None => 0,
        };

        let mut worker = Self {
            store,
            state_store,
            config,
            expected_next_height,
            recovered_horizon,
            current_root: recovered_root,
            current_root_node: None,
            node_cache,
            scratch: MptScratch::new(),
            blocks_since_dehydration: 0,
            has_measured_warm_root: false,
            undo_ring,
            flat_history,
            on_flat_history_detach,
        };

        let (height, root) = if config.journal_changesets {
            worker.replay_pending_journals(recovered_height)?
        } else {
            (recovered_height, recovered_root)
        };
        if let Some(h) = height {
            worker.recovered_horizon = Some(worker.recovered_horizon.map_or(h, |cur| cur.max(h)));
        }
        Ok((worker, height, root))
    }

    fn replay_pending_journals(
        &mut self,
        initial_height: Option<u32>,
    ) -> Result<(Option<u32>, Option<UInt256>), StateServiceError> {
        let prefix = StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_PENDING_CHANGESET]);
        let chunk_limit = self.config.max_batch_size.max(1);
        let mut cursor: Option<StorageKey> = None;
        let mut last_height = initial_height;
        let mut last_root = self.current_root;
        let mut total_replayed = 0usize;

        loop {
            let read_cache = lightweight_store_cache(Arc::clone(&self.store), true);
            let rows = neo_storage::persistence::ReadOnlyStore::seek_limited(
                &read_cache,
                Some(&prefix),
                cursor.as_ref(),
                SeekDirection::Forward,
                chunk_limit,
            );
            let row_count = rows.len();
            if row_count == 0 {
                break;
            }
            let mut stale_spans = Vec::new();
            let mut chunk = Vec::with_capacity(row_count);
            let mut next_expected = self.expected_next_height;
            for (key, item) in rows {
                let raw = key.key();
                let parsed_span = if raw.len() == 5 && raw[0] == PREFIX_PENDING_CHANGESET {
                    let h = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]);
                    Some((h, h))
                } else if raw.len() == 9 && raw[0] == PREFIX_PENDING_CHANGESET {
                    let start = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]);
                    let end = u32::from_be_bytes([raw[5], raw[6], raw[7], raw[8]]);
                    if start > end {
                        return Err(StateServiceError::new(format!(
                            "async MPT recovery: inverted pending journal span {start}..={end}"
                        )));
                    }
                    Some((start, end))
                } else {
                    None
                };
                if let Some((start, end)) = parsed_span {
                    if initial_height.is_some_and(|cur| end <= cur) {
                        stale_spans.push((start, end));
                    } else if initial_height.is_some_and(|cur| start <= cur && end > cur) {
                        return Err(StateServiceError::new(format!(
                            "async MPT recovery: pending journal span {start}..={end} straddles local root {initial_height:?}"
                        )));
                    } else {
                        if start != next_expected {
                            return Err(StateServiceError::new(format!(
                                "async MPT recovery: non-contiguous pending journal span {start}..={end} (expected {next_expected})"
                            )));
                        }
                        let changeset = decode_changeset_journal(item.value())?;
                        chunk.push(AsyncBlockWork {
                            span_start_height: start,
                            height: end,
                            block_hash: UInt256::zero(),
                            changeset,
                            reverse_changes: None,
                            journaled: true,
                        });
                        next_expected = end.checked_add(1).ok_or_else(|| {
                            StateServiceError::new(
                                "async MPT recovery: pending journal height overflows u32",
                            )
                        })?;
                    }
                }
                cursor = Some(key);
            }
            drop(read_cache);

            if !stale_spans.is_empty() {
                let mut cleanup = lightweight_store_cache(Arc::clone(&self.store), false);
                for (start, end) in stale_spans {
                    let _ = cleanup.try_delete(pending_changeset_span_key(start, end));
                }
                cleanup.try_commit().map_err(|e| {
                    StateServiceError::new(format!("cleanup stale journal failed: {e}"))
                })?;
            }

            if !chunk.is_empty() {
                total_replayed = total_replayed.saturating_add(chunk.len());
                let (h, r, _, _) = self.process_batch(&mut chunk)?;
                last_height = Some(h);
                last_root = Some(r);
            }

            if row_count < chunk_limit {
                break;
            }
        }

        if total_replayed > 0 {
            debug!(
                target: "neo::state_service",
                count = total_replayed,
                "replayed pending async MPT changeset journal entries"
            );
        }
        Ok((last_height, last_root))
    }

    fn process_batch(
        &mut self,
        batch: &mut [AsyncBlockWork],
    ) -> Result<(u32, UInt256, u64, Option<(u64, u64)>), StateServiceError> {
        debug_assert!(!batch.is_empty());
        // Fail closed on any gap, duplicate, or out-of-order height before mutating state.
        let mut expected = self.expected_next_height;
        let mut logical_blocks_processed = 0u64;
        for work in batch.iter() {
            if work.span_start_height > work.height || work.span_start_height != expected {
                return Err(StateServiceError::new(format!(
                    "async MPT Stage-B received non-contiguous span {}..={} (expected {expected})",
                    work.span_start_height, work.height
                )));
            }
            logical_blocks_processed = logical_blocks_processed
                .saturating_add(u64::from(work.height - work.span_start_height) + 1);
            expected = work.height.checked_add(1).ok_or_else(|| {
                StateServiceError::new("async MPT Stage-B block height overflowed u32")
            })?;
        }

        let mut cache = StoreCache::new_from_snapshot(self.store.snapshot());
        let snapshot = cache.data_cache();
        let mut committed_roots: Vec<StateRoot> = Vec::with_capacity(batch.len());
        let batch_has_folded_span = batch.iter().any(|w| w.span_start_height < w.height);
        let batch_missing_reverse = batch.iter().any(|w| w.reverse_changes.is_none());
        if (batch_has_folded_span || batch_missing_reverse) && self.flat_history.is_some() {
            debug!(
                target: "neo::state_service",
                folded_span = batch_has_folded_span,
                missing_reverse = batch_missing_reverse,
                "detaching flat history store during non-contiguous or reverse-less batch"
            );
            self.detach_flat_history();
        }
        if self.config.fold_batch_roots && batch.len() > 1 && self.flat_history.is_some() {
            debug!(
                target: "neo::state_service",
                "detaching flat history store during fold_batch_roots multi-block batch"
            );
            self.detach_flat_history();
        }
        let mut undo_records: Vec<(
            u32,
            UInt256,
            UInt256,
            Option<Vec<(Vec<u8>, Option<Vec<u8>>)>>,
        )> = if (self.undo_ring.is_some() || self.flat_history.is_some())
            && !self.config.fold_batch_roots
        {
            Vec::with_capacity(batch.len())
        } else {
            Vec::new()
        };
        let mut folded_away = 0u64;

        let next_root_node = if self.config.fold_batch_roots && batch.len() > 1 {
            // Prefix-folding catch-up mode: coalesce duplicate keys across all queued blocks
            // via last-write-wins before running a single MPT update for the batch tip.
            let mut total_ops = 0usize;
            let mut folded = BTreeMap::<Vec<u8>, Option<Vec<u8>>>::new();
            for work in batch.iter() {
                total_ops = total_ops.saturating_add(work.changeset.len());
                for (k, v) in &work.changeset {
                    folded.insert(k.clone(), v.clone());
                }
            }
            folded_away = total_ops.saturating_sub(folded.len()) as u64;
            let tip = batch.last().expect("non-empty batch");
            let mut changes: Vec<(Vec<u8>, Option<Vec<u8>>)> = folded.into_iter().collect();
            let (root_hash, root_node) = self.apply_single_changeset(snapshot, &mut changes)?;
            let state_root = StateRoot::new_current(tip.height, root_hash);
            let known_fresh = self.recovered_horizon.is_none_or(|h| tip.height > h);
            stage_state_root_record(snapshot, &state_root, known_fresh)?;
            committed_roots.push(state_root);
            root_node
        } else if !self.config.full_state {
            // Pruned PathTrie canonical mode: keep ONE `PathTrie` open across the entire
            // Stage-B batch, computing exact canonical `StateRoot(h)` at every height while
            // flushing dirty `[0xf1, path...]` nodes to MDBX only once per batch.
            let empty_hash = Trie::<WorkerTrieStore<'_>>::empty_root_hash();
            let worker_store = Arc::new(WorkerTrieStore { snapshot });
            let mut trie = match self.current_root_node.take() {
                Some(node) => {
                    PathTrie::from_root_node_and_scratch(worker_store, node, &mut self.scratch)
                }
                None => match self.current_root {
                    None => PathTrie::from_root_node_and_scratch(
                        worker_store,
                        Node::new(),
                        &mut self.scratch,
                    ),
                    Some(r) if r.is_zero() || r == empty_hash => {
                        PathTrie::from_root_node_and_scratch(
                            worker_store,
                            Node::new(),
                            &mut self.scratch,
                        )
                    }
                    Some(r) => PathTrie::open_verified(worker_store, r)
                        .map_err(|e| {
                            StateServiceError::new(format!("async path MPT open failed: {e}"))
                        })?
                        .ok_or_else(|| {
                            StateServiceError::new(format!(
                                "async path MPT root {r} missing from storage"
                            ))
                        })?,
                },
            }
            .with_node_cache(self.node_cache.clone())
            .with_verify_on_load(false);
            let mut working_root_hash = self.current_root;
            let mut trie_mutated = false;
            for work in batch.iter_mut() {
                let prev_root = working_root_hash.unwrap_or_else(UInt256::zero);
                let mut changes = std::mem::take(&mut work.changeset);
                if changes.len() > 1 && !changes.windows(2).all(|w| w[0].0 < w[1].0) {
                    changes.sort_by(|a, b| a.0.cmp(&b.0));
                    coalesce_sorted_last_write_wins(&mut changes);
                }
                let root_hash = if changes.is_empty() {
                    working_root_hash.unwrap_or(empty_hash)
                } else {
                    trie_mutated = true;
                    let parallel = changes.len() >= 64;
                    trie.apply_owned_batch_draining(&mut changes).map_err(|e| {
                        StateServiceError::new(format!("async path MPT batch failed: {e}"))
                    })?;
                    if trie.root().is_empty() {
                        empty_hash
                    } else {
                        trie.rehash_in_memory_with_parallelism(parallel)
                            .map_err(|e| {
                                StateServiceError::new(format!("async path MPT rehash failed: {e}"))
                            })?
                    }
                };
                let state_root = StateRoot::new_current(work.height, root_hash);
                let known_fresh = self.recovered_horizon.is_none_or(|h| work.height > h);
                stage_state_root_record(snapshot, &state_root, known_fresh)?;
                if self.flat_history.is_some() && root_hash != prev_root {
                    crate::state_service::commit_handlers::stage_root_height_raw_in_snapshot(
                        snapshot,
                        &root_hash,
                        work.height,
                    )?;
                }
                if self.undo_ring.is_some() || self.flat_history.is_some() {
                    undo_records.push((
                        work.height,
                        prev_root,
                        root_hash,
                        work.reverse_changes.take(),
                    ));
                }
                committed_roots.push(state_root);
                working_root_hash = Some(root_hash);
            }
            if trie_mutated {
                trie.flush_dirty_nodes().map_err(|e| {
                    StateServiceError::new(format!("async path MPT batch flush failed: {e}"))
                })?;
            }
            trie.into_root_and_scratch(&mut self.scratch)
        } else {
            // Canonical per-block mode: exact StateRoot(h) computed and staged for EVERY block.
            let mut working_root_node = self.current_root_node.take();
            let mut working_root_hash = self.current_root;
            for work in batch.iter_mut() {
                let prev_root = working_root_hash.unwrap_or_else(UInt256::zero);
                let mut changes = std::mem::take(&mut work.changeset);
                if changes.len() > 1 && !changes.windows(2).all(|w| w[0].0 < w[1].0) {
                    // Stable sort preserves last-write-wins ordering if a caller submits
                    // multiple mutations for the same key within one changeset.
                    changes.sort_by(|a, b| a.0.cmp(&b.0));
                    coalesce_sorted_last_write_wins(&mut changes);
                }
                let (root_hash, updated_node) = self.apply_changeset_on_node(
                    snapshot,
                    working_root_hash,
                    working_root_node,
                    &mut changes,
                )?;
                let state_root = StateRoot::new_current(work.height, root_hash);
                let known_fresh = self.recovered_horizon.is_none_or(|h| work.height > h);
                stage_state_root_record(snapshot, &state_root, known_fresh)?;
                if self.flat_history.is_some() {
                    crate::state_service::commit_handlers::stage_root_height_raw_in_snapshot(
                        snapshot,
                        &root_hash,
                        work.height,
                    )?;
                }
                if self.undo_ring.is_some() || self.flat_history.is_some() {
                    undo_records.push((
                        work.height,
                        prev_root,
                        root_hash,
                        work.reverse_changes.take(),
                    ));
                }
                committed_roots.push(state_root);
                working_root_hash = Some(root_hash);
                working_root_node = Some(updated_node);
            }
            working_root_node.expect("batch had at least one block")
        };

        let last_root = committed_roots.last().expect("non-empty roots").clone();

        // Atomically advance `PREFIX_LOCAL_ROOT_INDEX` and remove processed journal entries.
        let mut cursor_raw_key = [0u8; 5];
        cursor_raw_key[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
        cursor_raw_key[4] = PREFIX_LOCAL_ROOT_INDEX;
        snapshot
            .stage_bulk_raw_slice(&cursor_raw_key, &u64::from(last_root.index).to_be_bytes())
            .map_err(|e| StateServiceError::new(format!("stage local root cursor: {e}")))?;

        if self.config.journal_changesets {
            for work in batch.iter().filter(|w| w.journaled) {
                let jkey = pending_changeset_span_key(work.span_start_height, work.height);
                snapshot.delete_unchecked(jkey).map_err(|e| {
                    StateServiceError::new(format!(
                        "delete processed journal at span {}..={}: {e}",
                        work.span_start_height, work.height
                    ))
                })?;
            }
        }

        cache.try_commit().map_err(|e| {
            StateServiceError::new(format!(
                "async MPT Stage-B commit failed at height {}: {e}",
                last_root.index
            ))
        })?;

        if self.undo_ring.is_some() || self.flat_history.is_some() {
            if self.config.fold_batch_roots && batch.len() > 1 {
                if let Some(ref ring) = self.undo_ring {
                    ring.clear();
                }
            } else {
                let mut history_batch = Vec::with_capacity(undo_records.len());
                let total_undo = undo_records.len();
                let ring_keep_from = self.undo_ring.as_ref().map_or(total_undo, |ring| {
                    total_undo.saturating_sub(ring.max_depth())
                });
                if let Some(ref ring) = self.undo_ring
                    && ring_keep_from > 0
                {
                    ring.clear();
                }
                let has_history = self.flat_history.is_some();
                for (idx, (h, prev_root, new_root, reverse_opt)) in
                    undo_records.into_iter().enumerate()
                {
                    match reverse_opt {
                        Some(reverse) => {
                            let need_ring = self.undo_ring.is_some() && idx >= ring_keep_from;
                            if has_history && need_ring {
                                history_batch.push(
                                    neo_storage::persistence::providers::static_file::FlatHistoryRecord {
                                        height: h,
                                        prev_root: prev_root.to_array(),
                                        new_root: new_root.to_array(),
                                        reverse_changes: reverse.clone(),
                                    },
                                );
                                if let Some(ref ring) = self.undo_ring {
                                    ring.record_block(h, prev_root, new_root, reverse);
                                }
                            } else if has_history {
                                history_batch.push(
                                    neo_storage::persistence::providers::static_file::FlatHistoryRecord {
                                        height: h,
                                        prev_root: prev_root.to_array(),
                                        new_root: new_root.to_array(),
                                        reverse_changes: reverse,
                                    },
                                );
                            } else if need_ring && let Some(ref ring) = self.undo_ring {
                                ring.record_block(h, prev_root, new_root, reverse);
                            }
                        }
                        None => {
                            if self.flat_history.is_some() {
                                self.detach_flat_history();
                            }
                            if let Some(ref ring) = self.undo_ring {
                                ring.clear();
                            }
                        }
                    }
                }
                if let Some(ref history) = self.flat_history
                    && !history_batch.is_empty()
                {
                    let durable = history_batch.len() == 1;
                    if let Err(err) = history.append_blocks_batch(&history_batch, durable) {
                        if err.to_string().contains("not contiguous") {
                            debug!(
                                target: "neo::state_service",
                                count = history_batch.len(),
                                error = %err,
                                "detaching flat history store after non-contiguous height jump"
                            );
                            self.detach_flat_history();
                        } else {
                            warn!(
                                target: "neo::state_service",
                                count = history_batch.len(),
                                error = %err,
                                "failed to append async flat history reverse changesets"
                            );
                        }
                    }
                }
            }
        }

        // Update warm root baseline only AFTER physical commit succeeded.
        self.expected_next_height = expected;
        self.recovered_horizon = Some(
            self.recovered_horizon
                .map_or(last_root.index, |cur| cur.max(last_root.index)),
        );
        self.current_root = Some(last_root.root_hash);
        self.blocks_since_dehydration = self
            .blocks_since_dehydration
            .saturating_add(logical_blocks_processed.min(usize::MAX as u64) as usize);
        let mut retained = next_root_node;
        let warm_stats = if self.blocks_since_dehydration >= 64 || !self.has_measured_warm_root {
            let check_dehydration = self.blocks_since_dehydration >= 64;
            if check_dehydration {
                self.blocks_since_dehydration = 0;
            }
            let (mut warm_nodes, mut warm_bytes) = retained.resolved_retention_stats();
            if check_dehydration && warm_nodes > ASYNC_NODE_CACHE_CAPACITY {
                if let Some(ref cache) = self.node_cache {
                    let mut collapsed_nodes = Vec::new();
                    retained.dehydrate_beyond_depth_with_visitor(6, &mut |hash, collapsed| {
                        collapsed_nodes.push((hash, Arc::new(collapsed.to_cached_node(hash))));
                    });
                    cache.put_batch(collapsed_nodes);
                } else {
                    retained.dehydrate_beyond_depth(6);
                }
                let updated = retained.resolved_retention_stats();
                warm_nodes = updated.0;
                warm_bytes = updated.1;
            }
            self.has_measured_warm_root = true;
            Some((warm_nodes as u64, warm_bytes as u64))
        } else {
            None
        };
        self.current_root_node = Some(retained);

        if let Some(ref state_store) = self.state_store
            && !state_store.on_local_roots_batch_committed(&committed_roots)
        {
            warn!(
                target: "neo::state_service",
                count = committed_roots.len(),
                last_index = last_root.index,
                "state store service rejected async Stage-B committed root batch"
            );
        }

        Ok((
            last_root.index,
            last_root.root_hash,
            folded_away,
            warm_stats,
        ))
    }

    fn apply_single_changeset(
        &mut self,
        snapshot: &PersistenceDataCache,
        changes: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) -> Result<(UInt256, Node), StateServiceError> {
        let root_node = self.current_root_node.take();
        self.apply_changeset_on_node(snapshot, self.current_root, root_node, changes)
    }

    fn apply_changeset_on_node(
        &mut self,
        snapshot: &PersistenceDataCache,
        previous_root: Option<UInt256>,
        root_node: Option<Node>,
        changes: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) -> Result<(UInt256, Node), StateServiceError> {
        let empty_hash = Trie::<WorkerTrieStore<'_>>::empty_root_hash();
        if changes.is_empty() {
            return match previous_root {
                Some(prev) => {
                    let node = root_node.unwrap_or_else(|| {
                        if prev.is_zero() || prev == empty_hash {
                            Node::new()
                        } else {
                            Node::new_hash(prev)
                        }
                    });
                    Ok((prev, node))
                }
                None => Ok((empty_hash, Node::new())),
            };
        }

        let worker_store = Arc::new(WorkerTrieStore { snapshot });
        if self.config.full_state {
            let start_node = root_node.unwrap_or_else(|| match previous_root {
                None => Node::new(),
                Some(r) if r.is_zero() || r == empty_hash => Node::new(),
                Some(r) => Node::new_hash(r),
            });
            let mut trie = Trie::new_with_root_node_and_scratch(
                worker_store,
                start_node,
                true,
                self.node_cache.clone(),
                &mut self.scratch,
            );
            trie.apply_sorted_owned_batch_draining(changes, true)
                .map_err(|e| StateServiceError::new(format!("async hash MPT batch failed: {e}")))?;
            trie.commit_with_parallelism(true).map_err(|e| {
                StateServiceError::new(format!("async hash MPT commit failed: {e}"))
            })?;
            let root_hash = trie.root_hash().unwrap_or(empty_hash);
            let next_root = trie.into_root_node_and_scratch(&mut self.scratch);
            Ok((root_hash, next_root))
        } else {
            let mut trie = match root_node {
                Some(node) => {
                    PathTrie::from_root_node_and_scratch(worker_store, node, &mut self.scratch)
                }
                None => match previous_root {
                    None => PathTrie::from_root_node_and_scratch(
                        worker_store,
                        Node::new(),
                        &mut self.scratch,
                    ),
                    Some(r) if r.is_zero() || r == empty_hash => {
                        PathTrie::from_root_node_and_scratch(
                            worker_store,
                            Node::new(),
                            &mut self.scratch,
                        )
                    }
                    Some(r) => PathTrie::open_verified(worker_store, r)
                        .map_err(|e| {
                            StateServiceError::new(format!("async path MPT open failed: {e}"))
                        })?
                        .ok_or_else(|| {
                            StateServiceError::new(format!(
                                "async path MPT root {r} missing from storage"
                            ))
                        })?,
                },
            }
            .with_node_cache(self.node_cache.clone())
            .with_verify_on_load(false);
            trie.apply_owned_batch_draining(changes)
                .map_err(|e| StateServiceError::new(format!("async path MPT batch failed: {e}")))?;
            trie.commit().map_err(|e| {
                StateServiceError::new(format!("async path MPT commit failed: {e}"))
            })?;
            let root_hash = trie.root_hash().unwrap_or(empty_hash);
            Ok((root_hash, trie.into_root_and_scratch(&mut self.scratch)))
        }
    }
}

fn stage_state_root_record(
    snapshot: &PersistenceDataCache,
    state_root: &StateRoot,
    known_fresh: bool,
) -> Result<(), StateServiceError> {
    let raw_key = state_root_record_raw_key(state_root.index);
    if known_fresh && state_root.witness.is_none() {
        let mut root_val = [0u8; 34];
        root_val[..32].copy_from_slice(state_root.root_hash.as_ref());
        root_val[32] = state_root.version;
        root_val[33] = 0;
        snapshot
            .stage_bulk_raw_slice(&raw_key, &root_val)
            .map_err(|e| StateServiceError::new(format!("stage state root: {e}")))?;
        return Ok(());
    }
    let key = state_root_record_key(state_root.index);
    if let Some(existing) = snapshot.try_get_uncached(&key) {
        let decoded = deserialize_state_root_record(state_root.index, existing.value())
            .ok_or_else(|| {
                StateServiceError::new(format!(
                    "corrupt existing state root at height {}",
                    state_root.index
                ))
            })?;
        if decoded.version != state_root.version || decoded.root_hash != state_root.root_hash {
            return Err(StateServiceError::new(format!(
                "state root conflict at height {}: existing {} != computed {}",
                state_root.index, decoded.root_hash, state_root.root_hash
            )));
        }
        if decoded.witness.is_none() {
            snapshot
                .try_update(
                    key,
                    StorageItem::from_bytes(serialize_state_root_record(state_root)),
                )
                .map_err(|e| StateServiceError::new(format!("update state root: {e}")))?;
        }
    } else if state_root.witness.is_none() {
        let mut root_val = [0u8; 34];
        root_val[..32].copy_from_slice(state_root.root_hash.as_ref());
        root_val[32] = state_root.version;
        root_val[33] = 0;
        snapshot
            .stage_bulk_raw_slice(&raw_key, &root_val)
            .map_err(|e| StateServiceError::new(format!("stage state root: {e}")))?;
    } else {
        snapshot
            .try_add(
                key,
                StorageItem::from_bytes(serialize_state_root_record(state_root)),
            )
            .map_err(|e| StateServiceError::new(format!("add state root: {e}")))?;
    }
    Ok(())
}

fn verify_root_node_present(
    cache: &StoreCache,
    full_state: bool,
    root_hash: UInt256,
    height: u32,
) -> Result<(), StateServiceError> {
    if root_hash
        == Trie::<crate::state_service::commit_handlers::TrieNodeReader<'_>>::empty_root_hash()
    {
        return Ok(());
    }
    let reader = Arc::new(crate::state_service::commit_handlers::TrieNodeReader::new(
        cache,
    ));
    if full_state {
        let present = reader
            .try_get(&node_key(&root_hash))
            .map_err(|e| StateServiceError::new(format!("read trie root {root_hash}: {e}")))?
            .is_some();
        if !present {
            return Err(StateServiceError::new(format!(
                "missing hash-based trie root {root_hash} for height {height}"
            )));
        }
    } else {
        let verified = PathTrie::open_verified(reader, root_hash)
            .map_err(|e| StateServiceError::new(format!("verify path trie root {root_hash}: {e}")))?
            .is_some();
        if !verified {
            return Err(StateServiceError::new(format!(
                "missing or mismatched path-based trie root {root_hash} for height {height}"
            )));
        }
    }
    Ok(())
}

fn coalesce_sorted_last_write_wins(changes: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>) {
    if changes.len() < 2 {
        return;
    }
    let mut write = 0usize;
    for read in 1..changes.len() {
        if changes[write].0 == changes[read].0 {
            changes.swap(write, read);
        } else {
            write += 1;
            if write != read {
                changes.swap(write, read);
            }
        }
    }
    changes.truncate(write + 1);
}

struct WorkerPanicGuard {
    shared: Arc<PipelineShared>,
    armed: bool,
}

impl WorkerPanicGuard {
    fn new(shared: Arc<PipelineShared>) -> Self {
        Self {
            shared,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WorkerPanicGuard {
    fn drop(&mut self) {
        if self.armed {
            self.shared.queued_blocks.store(0, Ordering::Release);
            self.shared.record_failure(StateServiceError::new(
                "async MPT Stage-B worker thread panicked",
            ));
        }
    }
}

/// Non-blocking Stage-A -> Stage-B asynchronous state-root pipeline handle.
pub struct AsyncStateRootPipeline {
    sender: Option<SyncSender<Vec<(AsyncBlockWork, u64)>>>,
    submit_next_height: Mutex<u32>,
    worker: Option<JoinHandle<()>>,
    shared: Arc<PipelineShared>,
    store: Arc<dyn Store>,
    config: AsyncStateRootConfig,
}

impl std::fmt::Debug for AsyncStateRootPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncStateRootPipeline")
            .field("config", &self.config)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl AsyncStateRootPipeline {
    /// Starts the Stage-B background MPT pipeline, recovering any persisted
    /// local root baseline and replaying pending crash-recovery journal records.
    pub fn start(
        store: Arc<dyn Store>,
        state_store: Option<Arc<dyn StateStoreService>>,
        config: AsyncStateRootConfig,
    ) -> Result<Self, StateServiceError> {
        Self::start_with_undo_ring(store, state_store, config, None)
    }

    /// Variant of [`Self::start`] that also populates `undo_ring` after each
    /// canonical pruned-mode commit so recent historical proofs stay available.
    pub fn start_with_undo_ring(
        store: Arc<dyn Store>,
        state_store: Option<Arc<dyn StateStoreService>>,
        config: AsyncStateRootConfig,
        undo_ring: Option<Arc<StateUndoRing>>,
    ) -> Result<Self, StateServiceError> {
        Self::start_with_history(store, state_store, config, undo_ring, None)
    }

    /// Variant of [`Self::start_with_undo_ring`] that also appends reverse
    /// deltas to a durable [`FlatHistoryStore`](neo_storage::persistence::providers::static_file::FlatHistoryStore).
    pub fn start_with_history(
        store: Arc<dyn Store>,
        state_store: Option<Arc<dyn StateStoreService>>,
        config: AsyncStateRootConfig,
        undo_ring: Option<Arc<StateUndoRing>>,
        flat_history: Option<
            Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>,
        >,
    ) -> Result<Self, StateServiceError> {
        Self::start_with_history_and_cache(
            store,
            state_store,
            config,
            undo_ring,
            flat_history,
            None,
        )
    }

    /// Variant of [`Self::start_with_history`] sharing an existing `GlobalNodeCache`
    /// with `StateServiceCommitHandlers` so Prometheus cache metrics reflect live Stage-B activity.
    pub fn start_with_history_and_cache(
        store: Arc<dyn Store>,
        state_store: Option<Arc<dyn StateStoreService>>,
        config: AsyncStateRootConfig,
        undo_ring: Option<Arc<StateUndoRing>>,
        flat_history: Option<
            Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>,
        >,
        shared_node_cache: Option<Arc<GlobalNodeCache>>,
    ) -> Result<Self, StateServiceError> {
        Self::start_with_history_cache_and_detach(
            store,
            state_store,
            config,
            undo_ring,
            flat_history,
            shared_node_cache,
            None,
        )
    }

    /// Variant of [`Self::start_with_history_and_cache`] that notifies the parent
    /// commit handler when Stage-B detaches `FlatHistoryStore` on a height jump.
    pub fn start_with_history_cache_and_detach(
        store: Arc<dyn Store>,
        state_store: Option<Arc<dyn StateStoreService>>,
        config: AsyncStateRootConfig,
        undo_ring: Option<Arc<StateUndoRing>>,
        flat_history: Option<
            Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>,
        >,
        shared_node_cache: Option<Arc<GlobalNodeCache>>,
        on_flat_history_detach: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, StateServiceError> {
        if config.full_state && config.fold_batch_roots {
            return Err(StateServiceError::new(
                "async MPT pipeline cannot enable fold_batch_roots in full_state archive mode",
            ));
        }
        let queue_cap = config.queue_capacity.max(1);
        let max_batch = config.max_batch_size.max(1);
        let max_queued_bytes = config.max_queued_bytes.max(1);
        let config = AsyncStateRootConfig {
            queue_capacity: queue_cap,
            max_queued_bytes,
            max_batch_size: max_batch,
            ..config
        };

        let (mut worker, recovered_height, recovered_root) = StageBWorker::recover_and_init(
            Arc::clone(&store),
            state_store,
            config,
            undo_ring,
            flat_history,
            shared_node_cache,
            on_flat_history_detach,
        )?;
        let next_submit_height = worker.expected_next_height;
        let shared = Arc::new(PipelineShared::new(recovered_height, recovered_root));
        let channel_cap = queue_cap.clamp(4, 4096);
        let (tx, rx) = mpsc::sync_channel::<Vec<(AsyncBlockWork, u64)>>(channel_cap);

        let shared_for_worker = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("neo-mpt-stage-b".to_string())
            .spawn(move || {
                let mut panic_guard = WorkerPanicGuard::new(Arc::clone(&shared_for_worker));
                let mut batch = Vec::with_capacity(max_batch);
                let mut pending_overflow: std::collections::VecDeque<(AsyncBlockWork, u64)> =
                    std::collections::VecDeque::new();
                loop {
                    batch.clear();
                    let mut batch_bytes = 0u64;
                    if let Some((first, first_bytes)) = pending_overflow.pop_front() {
                        batch_bytes = first_bytes;
                        batch.push(first);
                    } else {
                        let Ok(chunk) = rx.recv() else {
                            break;
                        };
                        for (item, item_bytes) in chunk {
                            if batch.len() < max_batch {
                                batch_bytes = batch_bytes.saturating_add(item_bytes);
                                batch.push(item);
                            } else {
                                pending_overflow.push_back((item, item_bytes));
                            }
                        }
                    }
                    while batch.len() < max_batch {
                        if let Some((item, item_bytes)) = pending_overflow.pop_front() {
                            batch_bytes = batch_bytes.saturating_add(item_bytes);
                            batch.push(item);
                            continue;
                        }
                        match rx.try_recv() {
                            Ok(chunk) => {
                                for (item, item_bytes) in chunk {
                                    if batch.len() < max_batch {
                                        batch_bytes = batch_bytes.saturating_add(item_bytes);
                                        batch.push(item);
                                    } else {
                                        pending_overflow.push_back((item, item_bytes));
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }

                    let batch_len = batch.len() as u64;
                    let batch_result = match stage_b_rayon_pool() {
                        Some(pool) => pool.install(|| worker.process_batch(&mut batch)),
                        None => worker.process_batch(&mut batch),
                    };
                    match batch_result {
                        Ok((tip_height, tip_root, folded, warm_stats)) => {
                            if let Some((warm_nodes, warm_bytes)) = warm_stats {
                                shared_for_worker
                                    .warm_root_nodes
                                    .store(warm_nodes, Ordering::Relaxed);
                                shared_for_worker
                                    .warm_root_bytes
                                    .store(warm_bytes, Ordering::Relaxed);
                            }
                            shared_for_worker
                                .queued_blocks
                                .fetch_sub(batch_len, Ordering::AcqRel);
                            shared_for_worker.record_batch_committed(
                                tip_height,
                                tip_root,
                                batch_len,
                                batch_bytes,
                                folded,
                            );
                        }
                        Err(err) => {
                            shared_for_worker.queued_blocks.store(0, Ordering::Release);
                            error!(
                                target: "neo::state_service",
                                error = %err,
                                "async MPT Stage-B worker failed; failing closed"
                            );
                            panic_guard.disarm();
                            shared_for_worker.record_failure(err);
                            return;
                        }
                    }
                }
                panic_guard.disarm();
                shared_for_worker.mark_closed();
            })
            .map_err(|e| {
                StateServiceError::new(format!("failed to spawn Stage-B MPT worker thread: {e}"))
            })?;

        Ok(Self {
            sender: Some(tx),
            submit_next_height: Mutex::new(next_submit_height),
            worker: Some(handle),
            shared,
            store,
            config,
        })
    }

    /// Returns whether this pipeline folds multiple queued blocks into one tip root.
    #[inline]
    #[must_use]
    pub const fn folds_batch_roots(&self) -> bool {
        self.config.fold_batch_roots
    }

    /// Returns `true` when this pipeline writes crash-recovery changeset journals.
    #[inline]
    #[must_use]
    pub const fn journals_changesets(&self) -> bool {
        self.config.journal_changesets
    }

    /// Stages a crash-recovery changeset journal entry inside Stage A's block
    /// snapshot so a crash between Stage A commit and Stage B completion replays
    /// deterministically on startup.
    pub fn stage_journal_in_snapshot(
        snapshot: &PersistenceDataCache,
        height: u32,
        changeset: &[(Vec<u8>, Option<Vec<u8>>)],
    ) -> Result<(), StateServiceError> {
        let key = pending_changeset_key(height);
        let item = StorageItem::from_bytes(encode_changeset_journal(changeset)?);
        let res = if snapshot.try_get_uncached(&key).is_some() {
            snapshot.try_update(key, item)
        } else {
            snapshot.try_add(key, item)
        };
        res.map_err(|e| {
            StateServiceError::new(format!(
                "failed to stage pending changeset journal at height {height}: {e}"
            ))
        })
    }

    /// Submits one Stage-A committed block's changeset to Stage B.
    ///
    /// Enforces strictly contiguous block heights, returns immediately unless
    /// the bounded queue is full (backpressure), and fails closed if the
    /// Stage-B worker has encountered an error.
    pub fn submit(&self, work: AsyncBlockWork) -> Result<(), StateServiceError> {
        self.submit_batch(std::vec::Vec::from([work]))
    }

    /// Submits a contiguous batch of Stage-A committed blocks to Stage B after
    /// the physical Stage-A transaction has durably committed.
    ///
    /// Acquires byte-budget backpressure per item (never deadlocking even if
    /// the batch's aggregate bytes exceed `max_queued_bytes`) while validating
    /// strict contiguity across the entire batch before sending.
    pub fn submit_batch(&self, works: Vec<AsyncBlockWork>) -> Result<(), StateServiceError> {
        if works.is_empty() {
            return Ok(());
        }
        if let Some(ref err) = self.shared.state.lock().failed_error {
            return Err(err.clone());
        }
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| StateServiceError::new("async MPT pipeline already shut down"))?;
        let mut expected_height = self.submit_next_height.lock();
        let mut check = *expected_height;
        for work in &works {
            if work.span_start_height > work.height || work.span_start_height != check {
                return Err(StateServiceError::new(format!(
                    "async MPT pipeline received out-of-order span {}..={} (expected {check})",
                    work.span_start_height, work.height
                )));
            }
            check = work.height.checked_add(1).ok_or_else(|| {
                StateServiceError::new("async MPT pipeline height overflowed u32")
            })?;
        }
        let max_bytes = self.config.max_queued_bytes as u64;
        let max_chunk = self.config.max_batch_size.max(1);
        let mut iter = works.into_iter().peekable();
        while iter.peek().is_some() {
            let mut chunk: Vec<(AsyncBlockWork, u64)> = Vec::with_capacity(max_chunk);
            let mut chunk_bytes = 0u64;
            let mut chunk_last_height = *expected_height;
            while let Some(next_ref) = iter.peek() {
                if chunk.len() >= max_chunk {
                    break;
                }
                let next_bytes = estimate_changeset_bytes(&next_ref.changeset);
                if !chunk.is_empty() && chunk_bytes.saturating_add(next_bytes) > max_bytes {
                    break;
                }
                let work = iter.next().expect("peeked item exists");
                chunk_last_height = work.height;
                chunk_bytes = chunk_bytes.saturating_add(next_bytes);
                chunk.push((work, next_bytes));
            }
            let chunk_len = chunk.len() as u64;
            {
                let mut guard = self.shared.state.lock();
                while !guard.closed
                    && guard.failed_error.is_none()
                    && guard.queued_bytes > 0
                    && guard.queued_bytes.saturating_add(chunk_bytes) > max_bytes
                {
                    self.shared.condvar.wait(&mut guard);
                }
                if let Some(ref err) = guard.failed_error {
                    return Err(err.clone());
                }
                if guard.closed {
                    return Err(StateServiceError::new(
                        "async MPT worker closed before accepting block",
                    ));
                }
                guard.queued_bytes = guard.queued_bytes.saturating_add(chunk_bytes);
            }
            self.shared
                .queued_blocks
                .fetch_add(chunk_len, Ordering::AcqRel);
            let prev_submitted = self
                .shared
                .submitted_height
                .fetch_max(encode_opt_u32(Some(chunk_last_height)), Ordering::AcqRel);
            if let Err(err) = sender.send(chunk) {
                self.shared
                    .queued_blocks
                    .fetch_sub(chunk_len, Ordering::AcqRel);
                self.shared
                    .submitted_height
                    .store(prev_submitted, Ordering::Release);
                let mut guard = self.shared.state.lock();
                guard.queued_bytes = guard.queued_bytes.saturating_sub(chunk_bytes);
                self.shared.condvar.notify_all();
                if let Some(ref worker_err) = guard.failed_error {
                    return Err(worker_err.clone());
                }
                return Err(StateServiceError::new(format!(
                    "async MPT worker channel disconnected before accepting height {chunk_last_height}: {err}"
                )));
            }
            *expected_height = chunk_last_height.saturating_add(1);
        }
        Ok(())
    }

    /// Blocks until Stage B has durably computed and committed at least
    /// `target_height`, returning the exact `(computed_height, tip_root_hash)`.
    ///
    /// Unlike [`Self::wait_until_height`], this is suitable for catch-up folding
    /// (`fold_batch_roots = true`) where intermediate heights may not have
    /// individual `StateRoot` records persisted.
    pub fn wait_until_computed(
        &self,
        target_height: u32,
        timeout: Duration,
    ) -> Result<(u32, UInt256), StateServiceError> {
        let encoded_target = encode_opt_u32(Some(target_height));
        if self.shared.computed_height.load(Ordering::Acquire) >= encoded_target {
            let guard = self.shared.state.lock();
            if let Some(ref err) = guard.failed_error {
                return Err(err.clone());
            }
            if let (Some(h), Some(root)) = (guard.computed_height, guard.last_root_hash)
                && h >= target_height
            {
                return Ok((h, root));
            }
        }

        let deadline = Instant::now().checked_add(timeout);
        let mut guard = self.shared.state.lock();
        loop {
            if let Some(ref err) = guard.failed_error {
                return Err(err.clone());
            }
            if let (Some(h), Some(root)) = (guard.computed_height, guard.last_root_hash)
                && h >= target_height
            {
                return Ok((h, root));
            }
            if guard.closed {
                return Err(StateServiceError::new(format!(
                    "async MPT pipeline closed before reaching height {target_height}"
                )));
            }
            match deadline {
                Some(dl) => {
                    let wait_res = self.shared.condvar.wait_until(&mut guard, dl);
                    if wait_res.timed_out() {
                        if let Some(ref err) = guard.failed_error {
                            return Err(err.clone());
                        }
                        if let (Some(h), Some(root)) = (guard.computed_height, guard.last_root_hash)
                            && h >= target_height
                        {
                            return Ok((h, root));
                        }
                        return Err(StateServiceError::new(format!(
                            "timed out waiting for async MPT Stage-B to reach height {target_height} (computed={:?})",
                            guard.computed_height
                        )));
                    }
                }
                None => {
                    self.shared.condvar.wait(&mut guard);
                }
            }
        }
    }

    /// Blocks until Stage B has durably computed and committed `target_height`
    /// and returns the exact persisted `StateRoot(target_height)` hash.
    ///
    /// Fails closed if the record at `target_height` is missing (for example,
    /// an intermediate height folded away when `fold_batch_roots = true`) or
    /// corrupt — never substituting another height's root hash.
    pub fn wait_until_height(
        &self,
        target_height: u32,
        timeout: Duration,
    ) -> Result<UInt256, StateServiceError> {
        let _ = self.wait_until_computed(target_height, timeout)?;
        let cache = lightweight_store_cache(Arc::clone(&self.store), true);
        read_state_root_record(&cache, target_height)
            .map_err(StateServiceError::new)?
            .map(|rec| rec.root_hash)
            .ok_or_else(|| {
                StateServiceError::new(format!(
                    "state root record for height {target_height} was not persisted (folded or missing)"
                ))
            })
    }

    /// Waits until Stage B has processed every height submitted so far.
    pub fn flush(&self, timeout: Duration) -> Result<Option<u32>, StateServiceError> {
        let target = decode_opt_u32(self.shared.submitted_height.load(Ordering::Acquire));
        if let Some(h) = target {
            let _ = self.wait_until_computed(h, timeout)?;
        }
        Ok(target)
    }

    /// Returns a point-in-time snapshot of pipeline progress and batching telemetry.
    #[must_use]
    pub fn stats(&self) -> AsyncStateRootStats {
        let guard = self.shared.state.lock();
        AsyncStateRootStats {
            submitted_height: decode_opt_u32(self.shared.submitted_height.load(Ordering::Acquire)),
            computed_height: guard.computed_height,
            queued_blocks: self.shared.queued_blocks.load(Ordering::Acquire) as usize,
            queued_bytes: guard.queued_bytes as usize,
            batches_committed: self.shared.batches_committed.load(Ordering::Relaxed),
            blocks_processed: self.shared.blocks_processed.load(Ordering::Relaxed),
            keys_folded_away: self.shared.keys_folded_away.load(Ordering::Relaxed),
            last_root_hash: guard.last_root_hash,
        }
    }

    /// Returns `(resolved_nodes, estimated_bytes)` retained by the Stage-B worker's warm root.
    #[must_use]
    pub fn warm_root_retention_stats(&self) -> (usize, usize) {
        (
            self.shared.warm_root_nodes.load(Ordering::Relaxed) as usize,
            self.shared.warm_root_bytes.load(Ordering::Relaxed) as usize,
        )
    }

    /// Gracefully drains all queued work and stops the Stage-B worker thread.
    pub fn shutdown(mut self, timeout: Duration) -> Result<(), StateServiceError> {
        let flush_res = self.flush(timeout);
        drop(self.sender.take());
        let join_panicked = self
            .worker
            .take()
            .is_some_and(|handle| handle.join().is_err());
        if join_panicked {
            warn!(target: "neo::state_service", "async MPT Stage-B worker thread panicked");
            return Err(StateServiceError::new(
                "async MPT Stage-B worker thread panicked",
            ));
        }
        flush_res.map(|_| ())
    }
}

impl Drop for AsyncStateRootPipeline {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_service::commit_handlers::StateServiceCommitHandlers;
    use neo_storage::persistence::providers::MemoryStore;

    fn sample_changes(height: u32) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        // Hot key overwritten every block + unique per-block key + periodic delete.
        let hot_key = StorageKey::new(-6, vec![0x14, 0x01, 0x02]).to_array();
        out.push((hot_key, Some(height.to_le_bytes().to_vec())));
        let uniq_key = StorageKey::new(7, height.to_be_bytes().to_vec()).to_array();
        out.push((uniq_key, Some(vec![(height & 0xFF) as u8; 12])));
        if height >= 5 && height.is_multiple_of(3) {
            let old_key = StorageKey::new(7, (height - 4).to_be_bytes().to_vec()).to_array();
            out.push((old_key, None));
        }
        out
    }

    #[test]
    fn async_pipeline_matches_synchronous_commit_handlers_byte_for_byte() {
        for full_state in [true, false] {
            let sync_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
            let async_store: Arc<dyn Store> = Arc::new(MemoryStore::new());

            let sync_cache = Arc::new(StoreCache::new(Arc::clone(&sync_store)));
            let sync_handlers =
                StateServiceCommitHandlers::new_with_full_state(sync_cache, true, full_state)
                    .expect("sync handlers");

            let pipeline = AsyncStateRootPipeline::start(
                Arc::clone(&async_store),
                None,
                AsyncStateRootConfig {
                    full_state,
                    queue_capacity: 64,
                    max_queued_bytes: DEFAULT_ASYNC_MAX_QUEUED_BYTES,
                    max_batch_size: 8,
                    fold_batch_roots: false,
                    journal_changesets: true,
                },
            )
            .expect("start pipeline");

            let mut expected_roots = Vec::new();
            for h in 0..32u32 {
                let changes = sample_changes(h);

                // Synchronous reference path.
                let mut sc = StoreCache::new_from_snapshot(sync_store.snapshot());
                for (k, v) in &changes {
                    let sk = StorageKey::from_bytes(k);
                    match v {
                        Some(bytes) => {
                            let item = StorageItem::from_bytes(bytes.clone());
                            if sc.data_cache().try_get_uncached(&sk).is_some() {
                                sc.try_update(sk, item).expect("update");
                            } else {
                                sc.try_add(sk, item).expect("add");
                            }
                        }
                        None => {
                            let _ = sc.try_delete(sk);
                        }
                    }
                }
                sync_handlers
                    .commit_block(h, sc.data_cache())
                    .expect("sync commit_block");
                sc.try_commit().expect("sync physical commit");
                let mut blk = neo_protocol::payloads::Block::new();
                blk.header.set_index(h);
                sync_handlers.blockchain_committed_handler(None, &blk);
                let sync_root = sync_handlers
                    .get_state_root(h)
                    .expect("sync root")
                    .root_hash;
                expected_roots.push(sync_root);

                // Stage A commits plain state + crash-recovery journal, then hands off async.
                let mut stage_a = StoreCache::new_from_snapshot(async_store.snapshot());
                AsyncStateRootPipeline::stage_journal_in_snapshot(
                    stage_a.data_cache(),
                    h,
                    &changes,
                )
                .expect("stage journal");
                stage_a.try_commit().expect("stage A commit");

                pipeline
                    .submit(AsyncBlockWork {
                        span_start_height: h,
                        height: h,
                        block_hash: UInt256::zero(),
                        changeset: changes,
                        reverse_changes: None,
                        journaled: true,
                    })
                    .expect("submit");
            }

            let tip_root = pipeline
                .wait_until_height(31, Duration::from_secs(10))
                .expect("wait tip");
            assert_eq!(tip_root, expected_roots[31]);

            let verify_cache = StoreCache::new(Arc::clone(&async_store));
            for (h, expected) in expected_roots.iter().enumerate() {
                let rec = read_state_root_record(&verify_cache, h as u32)
                    .expect("read")
                    .expect("present");
                assert_eq!(
                    rec.root_hash, *expected,
                    "full_state={full_state}: height {h} root mismatch"
                );
                // Processed crash-recovery journals must have been deleted atomically.
                assert!(
                    verify_cache.get(&pending_changeset_key(h as u32)).is_none(),
                    "journal at height {h} should be cleaned up"
                );
            }

            let stats = pipeline.stats();
            assert_eq!(stats.computed_height, Some(31));
            assert_eq!(stats.blocks_processed, 32);
            assert_eq!(stats.queued_blocks, 0);
            assert_eq!(stats.queued_bytes, 0);
            pipeline.shutdown(Duration::from_secs(5)).expect("shutdown");
        }
    }

    #[test]
    fn async_pipeline_crash_recovery_replays_unprocessed_stage_a_journals() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());

        // Simulate Stage A committing heights 0..5 with journals, then crashing before Stage B runs.
        let mut expected_trie = PathTrie::new(Arc::new(neo_mpt::MemorySnapshot::new()));
        for h in 0..5u32 {
            let changes = sample_changes(h);
            expected_trie.apply_batch(&changes).expect("ref apply");
            expected_trie.commit().expect("ref commit");

            let mut stage_a = StoreCache::new_from_snapshot(store.snapshot());
            AsyncStateRootPipeline::stage_journal_in_snapshot(stage_a.data_cache(), h, &changes)
                .expect("stage journal");
            stage_a.try_commit().expect("stage A commit");
        }
        let expected_tip = expected_trie.root_hash().expect("expected tip");

        // Startup must recover and replay all 5 journals automatically!
        let pipeline = AsyncStateRootPipeline::start(
            Arc::clone(&store),
            None,
            AsyncStateRootConfig {
                full_state: false,
                journal_changesets: true,
                ..AsyncStateRootConfig::default()
            },
        )
        .expect("recover startup");

        let recovered_root = pipeline
            .wait_until_height(4, Duration::from_secs(5))
            .expect("recovered height 4");
        assert_eq!(recovered_root, expected_tip);

        let verify = StoreCache::new(Arc::clone(&store));
        for h in 0..5u32 {
            assert!(verify.get(&pending_changeset_key(h)).is_none());
        }
        pipeline.shutdown(Duration::from_secs(5)).expect("shutdown");
    }

    #[test]
    fn async_pipeline_catch_up_folding_matches_tip_root_and_eliminates_redundant_writes() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut ref_trie = PathTrie::new(Arc::new(neo_mpt::MemorySnapshot::new()));
        let mut works = Vec::new();
        for h in 0..20u32 {
            let changes = sample_changes(h);
            ref_trie.apply_batch(&changes).expect("ref apply");
            works.push(AsyncBlockWork {
                span_start_height: h,
                height: h,
                block_hash: UInt256::zero(),
                changeset: changes,
                reverse_changes: None,
                journaled: false,
            });
        }
        ref_trie.commit().expect("ref commit");
        let expected_tip = ref_trie.root_hash().expect("expected tip");

        let pipeline = AsyncStateRootPipeline::start(
            Arc::clone(&store),
            None,
            AsyncStateRootConfig {
                full_state: false,
                queue_capacity: 64,
                max_queued_bytes: DEFAULT_ASYNC_MAX_QUEUED_BYTES,
                max_batch_size: 32,
                fold_batch_roots: true,
                journal_changesets: false,
            },
        )
        .expect("start folding pipeline");

        for w in works {
            pipeline.submit(w).expect("submit");
        }
        let actual_tip = pipeline
            .wait_until_height(19, Duration::from_secs(10))
            .expect("wait folding tip");
        assert_eq!(actual_tip, expected_tip);
        let (computed_h, computed_root) = pipeline
            .wait_until_computed(10, Duration::from_secs(5))
            .expect("wait_until_computed");
        assert_eq!(computed_h, 19);
        assert_eq!(computed_root, expected_tip);
        // Any intermediate height folded away must fail closed instead of returning tip's hash.
        let stats = pipeline.stats();
        if stats.batches_committed < 20 {
            let any_missing = (0..19u32).any(|h| {
                pipeline
                    .wait_until_height(h, Duration::from_secs(1))
                    .is_err()
            });
            assert!(
                any_missing,
                "folded intermediate heights should fail closed in wait_until_height"
            );
        }
        pipeline.shutdown(Duration::from_secs(5)).expect("shutdown");
    }

    #[test]
    fn async_pipeline_rejects_invalid_config_gaps_and_preserves_duplicate_key_lww() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());

        // 1) Reject archive + fold_batch_roots combination.
        assert!(
            AsyncStateRootPipeline::start(
                Arc::clone(&store),
                None,
                AsyncStateRootConfig {
                    full_state: true,
                    fold_batch_roots: true,
                    ..AsyncStateRootConfig::default()
                },
            )
            .is_err()
        );

        // 2) Duplicate keys in one changeset must preserve last-write-wins in canonical mode,
        //    and out-of-order / skipped heights must be rejected.
        let pipeline = AsyncStateRootPipeline::start(
            Arc::clone(&store),
            None,
            AsyncStateRootConfig {
                full_state: false,
                fold_batch_roots: false,
                journal_changesets: false,
                ..AsyncStateRootConfig::default()
            },
        )
        .expect("start");
        let dup_key = StorageKey::new(7, vec![0xAA]).to_array();
        pipeline
            .submit(AsyncBlockWork {
                span_start_height: 0,
                height: 0,
                block_hash: UInt256::zero(),
                changeset: vec![
                    (dup_key.clone(), Some(vec![1u8; 4])),
                    (dup_key.clone(), Some(vec![2u8; 4])),
                ],
                reverse_changes: None,
                journaled: false,
            })
            .expect("submit height 0");
        // Height 2 (gap) and height 0 (duplicate) must be rejected.
        assert!(
            pipeline
                .submit(AsyncBlockWork {
                    span_start_height: 2,
                    height: 2,
                    block_hash: UInt256::zero(),
                    changeset: Vec::new(),
                    reverse_changes: None,
                    journaled: false,
                })
                .is_err()
        );
        assert!(
            pipeline
                .submit(AsyncBlockWork {
                    span_start_height: 0,
                    height: 0,
                    block_hash: UInt256::zero(),
                    changeset: Vec::new(),
                    reverse_changes: None,
                    journaled: false,
                })
                .is_err()
        );
        let actual_root = pipeline
            .wait_until_height(0, Duration::from_secs(5))
            .expect("height 0 root");
        let mut ref_trie = PathTrie::new(Arc::new(neo_mpt::MemorySnapshot::new()));
        ref_trie.put(&dup_key, &[2u8; 4]).expect("ref put");
        ref_trie.commit().expect("ref commit");
        assert_eq!(actual_root, ref_trie.root_hash().expect("ref root"));
        pipeline.shutdown(Duration::from_secs(5)).expect("shutdown");

        // 3) Gap in crash-recovery journals must fail closed at startup.
        let gap_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut sc = StoreCache::new_from_snapshot(gap_store.snapshot());
        AsyncStateRootPipeline::stage_journal_in_snapshot(sc.data_cache(), 0, &sample_changes(0))
            .expect("stage 0");
        AsyncStateRootPipeline::stage_journal_in_snapshot(sc.data_cache(), 2, &sample_changes(2))
            .expect("stage 2");
        sc.try_commit().expect("commit gap journals");
        assert!(
            AsyncStateRootPipeline::start(
                gap_store,
                None,
                AsyncStateRootConfig {
                    full_state: false,
                    journal_changesets: true,
                    ..AsyncStateRootConfig::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn commit_handlers_async_pipeline_matches_sync_state_roots() {
        for full_state in [true, false] {
            let sync_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
            let sync_cache = Arc::new(StoreCache::new_from_snapshot(sync_store.snapshot()));
            let sync_handlers =
                crate::state_service::StateServiceCommitHandlers::new_with_full_state(
                    Arc::clone(&sync_cache),
                    true,
                    full_state,
                )
                .expect("sync handlers");

            let async_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
            let async_cache = Arc::new(StoreCache::new_from_snapshot(async_store.snapshot()));
            let async_handlers =
                crate::state_service::StateServiceCommitHandlers::new_with_full_state(
                    Arc::clone(&async_cache),
                    true,
                    full_state,
                )
                .expect("async handlers");
            async_handlers
                .enable_async_pipeline(
                    Arc::clone(&async_store),
                    None,
                    AsyncStateRootConfig {
                        full_state,
                        ..AsyncStateRootConfig::default()
                    },
                )
                .expect("enable async pipeline");

            for height in 0u32..5 {
                let mut header = neo_protocol::payloads::Header::new();
                header.set_index(height);
                let block = neo_protocol::payloads::Block::from_parts(header, Vec::new());

                let mut sync_snap = StoreCache::new_from_snapshot(sync_store.snapshot());
                let mut async_snap = StoreCache::new_from_snapshot(async_store.snapshot());
                for (k, v) in sample_changes(height) {
                    let sk = StorageKey::from_bytes(&k);
                    if let Some(val) = v {
                        let item = StorageItem::from_bytes(val);
                        if sync_snap.data_cache().try_get_uncached(&sk).is_some() {
                            sync_snap.try_update(sk.clone(), item.clone()).unwrap();
                            async_snap.try_update(sk, item).unwrap();
                        } else {
                            sync_snap.try_add(sk.clone(), item.clone()).unwrap();
                            async_snap.try_add(sk, item).unwrap();
                        }
                    } else {
                        sync_snap.try_delete(sk.clone()).unwrap();
                        async_snap.try_delete(sk).unwrap();
                    }
                }

                sync_handlers
                    .try_blockchain_committing_handler(None, &block, sync_snap.data_cache(), &[])
                    .expect("sync committing");
                sync_snap.try_commit().expect("sync commit");
                sync_handlers.blockchain_committed_handler(None, &block);

                async_handlers
                    .try_blockchain_committing_handler(None, &block, async_snap.data_cache(), &[])
                    .expect("async committing");
                async_snap.try_commit().expect("async commit");
                async_handlers.blockchain_committed_handler(None, &block);
            }

            let async_root = async_handlers
                .wait_until_height(4, Duration::from_secs(10))
                .expect("wait async")
                .expect("async enabled");
            assert_eq!(
                Some(async_root),
                sync_handlers.current_root_hash(),
                "async StateRoot diverged from sync (full_state={full_state})"
            );
            assert_eq!(
                async_handlers.current_root_hash(),
                sync_handlers.current_root_hash()
            );
            if !full_state {
                assert_eq!(
                    async_handlers.undo_ring().len(),
                    5,
                    "pruned async pipeline must populate StateUndoRing for every committed block"
                );
                let sync_tip = sync_handlers.current_root_hash().expect("sync tip");
                let sync_ops = sync_handlers
                    .undo_ring()
                    .rollback_ops_for_root(
                        sync_tip,
                        read_state_root_record(&StoreCache::new(Arc::clone(&sync_store)), 1)
                            .expect("read sync h1")
                            .expect("sync h1 present")
                            .root_hash,
                    )
                    .expect("sync undo ops");
                let async_h1 =
                    read_state_root_record(&StoreCache::new(Arc::clone(&async_store)), 1)
                        .expect("read async h1")
                        .expect("async h1 present")
                        .root_hash;
                let async_ops = async_handlers
                    .undo_ring()
                    .rollback_ops_for_root(async_root, async_h1)
                    .expect("async undo ops");
                assert_eq!(
                    async_ops, sync_ops,
                    "async undo deltas must match sync undo deltas byte-for-byte"
                );
                assert_eq!(
                    async_ops, sync_ops,
                    "async undo deltas must match sync undo deltas byte-for-byte"
                );
                // Reconstruct historical height-1 PathTrie strictly in RAM from tip
                // and verify the hot key holds its height-1 value (1u32 LE), not tip's value (4u32 LE).
                struct StoreTrieReader(Arc<dyn Store>);
                impl MptStoreSnapshot for StoreTrieReader {
                    fn try_get(&self, key: &[u8]) -> neo_mpt::MptResult<Option<Vec<u8>>> {
                        let sk = TrieNodeStore::namespaced_key(key);
                        Ok(self.0.try_get(&sk).map(StorageItem::into_bytes))
                    }
                    fn put(&self, _key: Vec<u8>, _value: Vec<u8>) -> neo_mpt::MptResult<()> {
                        Err(neo_mpt::MptError::invalid("read-only"))
                    }
                    fn delete(&self, _key: Vec<u8>) -> neo_mpt::MptResult<()> {
                        Err(neo_mpt::MptError::invalid("read-only"))
                    }
                }
                let mut h1_trie = crate::state_service::undo_ring::reconstruct_path_trie_at_root(
                    Arc::new(StoreTrieReader(Arc::clone(&async_store))),
                    async_root,
                    async_h1,
                    &async_ops,
                )
                .expect("reconstruct h1")
                .expect("h1 trie present");
                let hot_key = StorageKey::new(-6, vec![0x14, 0x01, 0x02]).to_array();
                assert_eq!(
                    h1_trie.get(&hot_key).expect("read hot_key at h1"),
                    Some(1u32.to_le_bytes().to_vec()),
                    "reconstructed height-1 PathTrie must match exact historical hot key value"
                );
            }
        }
    }

    #[test]
    fn stage_b_commits_large_batch_when_all_caller_rayon_threads_wait_on_barrier() {
        let async_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let async_cache = Arc::new(StoreCache::new_from_snapshot(async_store.snapshot()));
        let async_handlers = Arc::new(
            crate::state_service::StateServiceCommitHandlers::new_with_full_state(
                Arc::clone(&async_cache),
                true,
                false,
            )
            .expect("async handlers"),
        );
        async_handlers
            .enable_async_pipeline(
                Arc::clone(&async_store),
                None,
                AsyncStateRootConfig {
                    full_state: false,
                    ..AsyncStateRootConfig::default()
                },
            )
            .expect("enable async pipeline");

        // Block 0 with >= 96 dirty leaves so PathTrie crosses parallel 16-nibble hashing threshold.
        let mut header = neo_protocol::payloads::Header::new();
        header.set_index(0);
        let block = neo_protocol::payloads::Block::from_parts(header, Vec::new());
        let mut snap = StoreCache::new_from_snapshot(async_store.snapshot());
        for i in 0u8..96 {
            let sk = StorageKey::new(-6, vec![0x14, i, 0xA5, i.wrapping_mul(13)]);
            let item = StorageItem::from_bytes(vec![i, i ^ 0x5A, 1, 2]);
            snap.try_add(sk, item).expect("add key");
        }
        async_handlers
            .try_blockchain_committing_handler(None, &block, snap.data_cache(), &[])
            .expect("committing");
        snap.try_commit().expect("commit");
        async_handlers.blockchain_committed_handler(None, &block);

        // Saturate a 2-thread Rayon pool waiting on Stage-B condvar simultaneously.
        let caller_pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("caller pool");
        let barrier = Arc::new(std::sync::Barrier::new(2));
        caller_pool.install(|| {
            rayon::join(
                || {
                    barrier.wait();
                    async_handlers
                        .wait_until_height(0, Duration::from_secs(5))
                        .expect("thread A wait")
                        .expect("root present");
                },
                || {
                    barrier.wait();
                    async_handlers
                        .wait_until_height(0, Duration::from_secs(5))
                        .expect("thread B wait")
                        .expect("root present");
                },
            );
        });
    }

    #[test]
    fn test_replay_mixed_span_and_single_journals() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let spans: Vec<(u32, u32, Vec<(Vec<u8>, Option<Vec<u8>>)>)> = vec![
            (
                0,
                2,
                vec![(StorageKey::new(1, vec![0x01]).to_array(), Some(vec![10]))],
            ),
            (
                3,
                3,
                vec![(StorageKey::new(1, vec![0x02]).to_array(), Some(vec![20]))],
            ),
            (
                4,
                6,
                vec![(StorageKey::new(1, vec![0x03]).to_array(), Some(vec![30]))],
            ),
        ];

        // Stage mixed span/single 0xf5 journals without advancing local root index.
        {
            let mut stage = StoreCache::new_from_snapshot(store.snapshot());
            for (start, end, changes) in &spans {
                let raw_key = pending_changeset_span_raw_key(*start, *end);
                let payload = encode_changeset_journal(changes).expect("encode");
                stage
                    .data_cache()
                    .stage_bulk_raw_slice(&raw_key, &payload)
                    .expect("stage span");
            }
            stage.try_commit().expect("commit journals");
        }

        // Restart pipeline: all mixed spans must replay cleanly and clear their 0xf5 keys.
        let pipeline = AsyncStateRootPipeline::start(
            Arc::clone(&store),
            None,
            AsyncStateRootConfig {
                full_state: false,
                ..AsyncStateRootConfig::default()
            },
        )
        .expect("restart pipeline");
        let stats = pipeline.stats();
        assert_eq!(stats.computed_height, Some(6));

        let verify = StoreCache::new(Arc::clone(&store));
        assert!(read_state_root_record(&verify, 6).expect("read").is_some());
        for (start, end, _) in &spans {
            assert!(
                verify
                    .get(&pending_changeset_span_key(*start, *end))
                    .is_none(),
                "journal span {start}..={end} must be deleted after replay"
            );
        }
        pipeline.shutdown(Duration::from_secs(5)).expect("shutdown");
    }

    #[test]
    fn async_recovery_detects_conflict_and_legacy_unsigned_root() {
        // Case 1: conflicting PREFIX_STATE_ROOT || 5 while local cursor is 4.
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let empty = Trie::<super::super::commit_handlers::TrieNodeStore>::empty_root_hash();
        {
            let mut cache = StoreCache::new(Arc::clone(&store));
            let r4 = StateRoot::new_current(4, empty);
            cache
                .data_cache()
                .try_add(
                    state_root_record_key(4),
                    StorageItem::from_bytes(serialize_state_root_record(&r4)),
                )
                .unwrap();
            let r5 = StateRoot::new_current(5, UInt256::from([0x77; 32]));
            cache
                .data_cache()
                .try_add(
                    state_root_record_key(5),
                    StorageItem::from_bytes(serialize_state_root_record(&r5)),
                )
                .unwrap();
            let cursor_key = StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_LOCAL_ROOT_INDEX]);
            cache
                .data_cache()
                .try_add(
                    cursor_key,
                    StorageItem::from_bytes(4u64.to_be_bytes().to_vec()),
                )
                .unwrap();
            cache.try_commit().unwrap();
        }
        let (mut worker, height, _) = StageBWorker::recover_and_init(
            Arc::clone(&store),
            None,
            AsyncStateRootConfig {
                full_state: false,
                journal_changesets: false,
                ..AsyncStateRootConfig::default()
            },
            None,
            None,
            None,
            None,
        )
        .expect("recover");
        assert_eq!(height, Some(4));
        assert_eq!(worker.recovered_horizon, Some(5));
        let mut batch = [AsyncBlockWork {
            span_start_height: 5,
            height: 5,
            block_hash: UInt256::zero(),
            changeset: Vec::new(),
            reverse_changes: None,
            journaled: false,
        }];
        let err = worker.process_batch(&mut batch).unwrap_err();
        assert!(err.to_string().contains("conflict"), "{err}");

        // Case 2: legacy DB with unsigned PREFIX_STATE_ROOT || 0 and no local cursor.
        let legacy: Arc<dyn Store> = Arc::new(MemoryStore::new());
        {
            let mut cache = StoreCache::new(Arc::clone(&legacy));
            let r0 = StateRoot::new_current(0, empty);
            cache
                .data_cache()
                .try_add(
                    state_root_record_key(0),
                    StorageItem::from_bytes(serialize_state_root_record(&r0)),
                )
                .unwrap();
            cache.try_commit().unwrap();
        }
        let (worker, height, _) = StageBWorker::recover_and_init(
            legacy,
            None,
            AsyncStateRootConfig {
                full_state: false,
                journal_changesets: false,
                ..AsyncStateRootConfig::default()
            },
            None,
            None,
            None,
            None,
        )
        .expect("recover legacy");
        assert_eq!(height, Some(0));
        assert_eq!(worker.expected_next_height, 1);
    }
}
