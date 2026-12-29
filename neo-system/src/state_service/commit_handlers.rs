//! Commit handlers for state service operations.
//!
//! This module provides handlers for committing state changes during block processing.
//! It implements the state root computation and persistence logic that runs during
//! blockchain commit events.
//!
//! # State root computation
//!
//! The state root is the Merkle Patricia Trie (MPT) root hash over the node's
//! contract storage. Each block's storage changes (from the block snapshot) are
//! applied to an incremental trie that extends the previously persisted root, so:
//! - blocks with different changes produce different roots,
//! - two nodes applying the same changes derive the identical root,
//! - any individual storage entry can be proven against a root with an MPT
//!   inclusion proof (see `state_verification::verify_merkle_proof`).
//!
//! # Persistence layout
//!
//! Both trie nodes and per-block root records are stored through the shared
//! [`StoreCache`] under the dedicated storage id `STATE_ROOT_STORAGE_ID`
//! (`i32::MIN`), which cannot collide with native contracts (small negative
//! ids) or deployed contracts (positive ids):
//! - root records: key `[PREFIX_STATE_ROOT] + index (u32, big-endian)`,
//!   and the validator-signed ones under `[PREFIX_VALIDATED_STATE_ROOT]`,
//! - trie nodes: key `[PREFIX_TRIE_NODE] + MPT node key`.
//!
//! Because both live in the shared store cache they commit atomically with the
//! block that produced them.
//!
//! # Reference
//! C# Neo StateService: neo/Plugins/StateService/StatePlugin.cs
//! - Blockchain_Committing event handler computes state roots
//! - Blockchain_Committed event handler notifies and persists state roots

use super::context::StateCommitContext;
use super::state_root::CURRENT_VERSION;
use super::{PostPersistCommit, StateRoot, ValidatedRootPersisted};
use crate::state_service::store::{PREFIX_LOCAL_ROOT_INDEX, PREFIX_VALIDATED_ROOT_INDEX};
use neo_mpt::{
    GlobalNodeCache, MptError, MptProfile, MptProfileSnapshot, MptResult, MptScratch,
    MptStoreSnapshot, PathTrie, Trie, node_key,
};
use neo_primitives::UInt256;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, StoreCache};
use neo_storage::types::{StorageItem, StorageKey};
use parking_lot::Mutex;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

mod batch_session;
mod blockchain;
mod handlers;
mod recovery;
#[cfg(test)]
mod tests;
mod trie_stores;

pub use batch_session::{StagedStateRootBatchCommit, StateRootBatchSession};
pub use trie_stores::StateRootNodeCacheStats;
pub(crate) use trie_stores::{
    DirectConsistentNodeReader, DirectSnapshotNodeReader, TrieNodeReader, TrieNodeStore,
};

/// Wall-clock substages of state-root commitment, emitted only when a sink is attached.
#[derive(Clone, Copy, Debug, Default)]
pub struct StateRootCommitProfile {
    /// Elapsed time extracting contract storage changes from the block snapshot.
    pub change_extraction: Duration,
    /// Total elapsed time updating and hashing the Merkle Patricia Trie.
    pub mpt: Duration,
    /// Fine-grained breakdown of MPT operations.
    pub mpt_detail: MptProfileSnapshot,
}

/// Observation-only state-root profiling callback.
pub type StateRootProfileSink = Arc<dyn Fn(StateRootCommitProfile) + Send + Sync>;

/// Error type for state service operations.
#[derive(Debug, Clone)]
pub struct StateServiceError {
    /// Human-readable error message.
    pub message: String,
}

impl std::fmt::Display for StateServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "State service error: {}", self.message)
    }
}

impl std::error::Error for StateServiceError {}

impl StateServiceError {
    /// Creates a new [`StateServiceError`] with the provided message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Dedicated storage identifier for state-service records.
///
/// Native contracts occupy small negative ids and deployed contracts positive
/// ids, so `i32::MIN` can never collide with either namespace.
pub(crate) const STATE_ROOT_STORAGE_ID: i32 = neo_execution::stateless::STATE_ROOT_STORAGE_ID;

/// Key prefix for persisted state-root records, followed by the block index
/// as a big-endian `u32` so records sort by height.
pub(crate) const PREFIX_STATE_ROOT: u8 = 0xf0;

/// Key prefix for the state roots the validators signed (see
/// [`StateRootStore`](crate::state_service::store::StateRootStore)), followed by the block
/// index as a big-endian `u32`, in the layout of the records under
/// [`PREFIX_STATE_ROOT`], with the witness.
pub(crate) const PREFIX_VALIDATED_STATE_ROOT: u8 = 0xf4;

/// Key prefix for persisted MPT trie nodes, followed by the trie-internal
/// node key (which already carries the MPT node prefix byte).
pub(crate) const PREFIX_TRIE_NODE: u8 = 0xf1;

/// Key prefix for reverse `root_hash -> height (u32 BE)` records used by
/// [`FlatHistoryStore`](neo_storage::persistence::providers::static_file::FlatHistoryStore)
/// to locate historical heights in O(1) without storing `0xf0` hash-keyed trie nodes.
pub(crate) const PREFIX_ROOT_HEIGHT: u8 = 0xf6;

/// Builds the 33-byte inline storage key mapping `root_hash` to its block height.
pub(crate) fn root_height_key(root_hash: &UInt256) -> StorageKey {
    let mut key = [0u8; 1 + neo_primitives::UINT256_SIZE];
    key[0] = PREFIX_ROOT_HEIGHT;
    key[1..].copy_from_slice(root_hash.as_ref());
    StorageKey::from_slice(STATE_ROOT_STORAGE_ID, &key)
}

/// Stages a `root_hash -> height (u32 BE)` index entry inside `snapshot`.
pub(crate) fn stage_root_height_in_snapshot(
    snapshot: &PersistenceDataCache,
    root_hash: &UInt256,
    height: u32,
) -> Result<(), StateServiceError> {
    let key = root_height_key(root_hash);
    let item = StorageItem::from_bytes(height.to_be_bytes().to_vec());
    let res = if snapshot.try_get_uncached(&key).is_some() {
        snapshot.try_update(key, item)
    } else {
        snapshot.try_add(key, item)
    };
    res.map_err(|e| {
        StateServiceError::new(format!(
            "failed to stage root-height index for {root_hash} at height {height}: {e}"
        ))
    })
}

/// Builds the fixed 37-byte raw store key for a `root_hash -> height (u32 BE)` index entry.
#[inline]
pub(crate) fn root_height_raw_key(root_hash: &UInt256) -> [u8; 37] {
    let mut raw = [0u8; 37];
    raw[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
    raw[4] = PREFIX_ROOT_HEIGHT;
    raw[5..37].copy_from_slice(root_hash.as_ref());
    raw
}

/// Stages a `root_hash -> height (u32 BE)` index entry directly via commit-only raw staging
/// without allocating a heap key/value or issuing a random B+Tree point-GET.
#[inline]
pub(crate) fn stage_root_height_raw_in_snapshot(
    snapshot: &PersistenceDataCache,
    root_hash: &UInt256,
    height: u32,
) -> Result<(), StateServiceError> {
    let raw_key = root_height_raw_key(root_hash);
    snapshot
        .stage_bulk_raw_slice(&raw_key, &height.to_be_bytes())
        .map_err(|e| {
            StateServiceError::new(format!(
                "failed to stage raw root-height index for {root_hash} at height {height}: {e}"
            ))
        })
}

/// Reads the block height recorded for `root_hash` under [`PREFIX_ROOT_HEIGHT`].
pub(crate) fn read_root_height(store_cache: &StoreCache, root_hash: &UInt256) -> Option<u32> {
    let item = store_cache.get(&root_height_key(root_hash))?;
    let bytes: [u8; 4] = item.value().try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

/// Builds the storage key under which the state-root record for `index` is
/// persisted.
pub(crate) fn state_root_record_key(index: u32) -> StorageKey {
    StorageKey::create_with_uint32(STATE_ROOT_STORAGE_ID, PREFIX_STATE_ROOT, index)
}

/// Builds the fixed-size 9-byte raw store key for a state-root record.
pub(crate) fn state_root_record_raw_key(index: u32) -> [u8; 9] {
    let mut key = [0u8; 9];
    key[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
    key[4] = PREFIX_STATE_ROOT;
    key[5..9].copy_from_slice(&index.to_be_bytes());
    key
}

/// Reads the validated (or fallback local) [`StateRoot`] at `index` directly
/// from a [`neo_storage::persistence::ConsistentRawReader`] without creating a
/// snapshot or `StoreCache`.
pub fn read_state_root_from_raw_reader(
    reader: &dyn neo_storage::persistence::ConsistentRawReader,
    index: u32,
) -> Result<Option<StateRoot>, StateServiceError> {
    let mut key = state_root_record_raw_key(index);
    key[4] = PREFIX_VALIDATED_STATE_ROOT;
    let mut decoded: Option<Result<StateRoot, StateServiceError>> = None;
    let found_validated = reader.with_raw_bytes(&key, &mut |raw| {
        decoded = Some(deserialize_state_root_record(index, raw).ok_or_else(|| {
            StateServiceError::new(format!(
                "malformed validated state root record at height {index}"
            ))
        }));
    });
    if found_validated {
        return decoded.transpose();
    }
    key[4] = PREFIX_STATE_ROOT;
    let found_local = reader.with_raw_bytes(&key, &mut |raw| {
        decoded = Some(deserialize_state_root_record(index, raw).ok_or_else(|| {
            StateServiceError::new(format!("malformed state root record at height {index}"))
        }));
    });
    if found_local {
        return decoded.transpose();
    }
    Ok(None)
}

/// Reads the durable local-commit cursor (`PREFIX_LOCAL_ROOT_INDEX`) directly
/// from a [`neo_storage::persistence::ConsistentRawReader`].
pub fn read_local_root_cursor_from_raw_reader(
    reader: &dyn neo_storage::persistence::ConsistentRawReader,
) -> Result<Option<u32>, StateServiceError> {
    let mut key = [0u8; 5];
    key[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
    key[4] = PREFIX_LOCAL_ROOT_INDEX;
    let mut decoded: Option<Result<u32, StateServiceError>> = None;
    let found = reader.with_raw_bytes(&key, &mut |raw| {
        let res = (|| -> Result<u32, StateServiceError> {
            let bytes: [u8; 8] = raw.try_into().map_err(|_| {
                StateServiceError::new("malformed persisted local state-root cursor")
            })?;
            u32::try_from(u64::from_be_bytes(bytes)).map_err(|_| {
                StateServiceError::new("persisted local state-root cursor exceeds u32 heights")
            })
        })();
        decoded = Some(res);
    });
    if !found {
        return Ok(None);
    }
    decoded.transpose()
}

/// Reads the validated (or fallback local) [`StateRoot`] at `index` directly
/// from a raw [`neo_storage::persistence::StoreSnapshot`] without constructing
/// a `StoreCache` or copying value bytes.
pub fn read_state_root_from_snapshot(
    snapshot: &dyn neo_storage::persistence::StoreSnapshot,
    index: u32,
) -> Result<Option<StateRoot>, StateServiceError> {
    let mut key = state_root_record_raw_key(index);
    key[4] = PREFIX_VALIDATED_STATE_ROOT;
    let mut decoded: Option<Result<StateRoot, StateServiceError>> = None;
    let found_validated = snapshot.with_raw_value_bytes(&key, &mut |raw| {
        decoded = Some(deserialize_state_root_record(index, raw).ok_or_else(|| {
            StateServiceError::new(format!(
                "malformed validated state root record at height {index}"
            ))
        }));
    });
    if found_validated {
        return decoded.transpose();
    }
    key[4] = PREFIX_STATE_ROOT;
    let found_local = snapshot.with_raw_value_bytes(&key, &mut |raw| {
        decoded = Some(deserialize_state_root_record(index, raw).ok_or_else(|| {
            StateServiceError::new(format!("malformed state root record at height {index}"))
        }));
    });
    if found_local {
        return decoded.transpose();
    }
    Ok(None)
}

/// Serializes a state-root record for storage.
///
/// Layout: `root_hash (32 bytes) + version (1 byte) + witness flag (1 byte)`
/// followed, when a witness is present, by length-prefixed invocation and
/// verification scripts (`u32` little-endian lengths).
pub(crate) fn serialize_state_root_record(state_root: &StateRoot) -> Vec<u8> {
    let mut value = Vec::with_capacity(34);
    value.extend_from_slice(state_root.root_hash.as_ref());
    value.push(state_root.version);
    if let Some(ref witness) = state_root.witness {
        value.push(1);
        let inv_len = witness.invocation_script().len() as u32;
        value.extend_from_slice(&inv_len.to_le_bytes());
        value.extend_from_slice(witness.invocation_script());
        let ver_len = witness.verification_script().len() as u32;
        value.extend_from_slice(&ver_len.to_le_bytes());
        value.extend_from_slice(witness.verification_script());
    } else {
        value.push(0);
    }
    value
}

/// Deserializes a state-root record persisted by
/// [`serialize_state_root_record`].
///
/// Returns `None` for malformed input (fail-closed); the block index is taken
/// from the caller because it is encoded in the storage key, not the value.
pub(crate) fn deserialize_state_root_record(index: u32, bytes: &[u8]) -> Option<StateRoot> {
    if bytes.len() < 34 {
        return None;
    }
    let root_hash = UInt256::from_bytes(&bytes[..32]).ok()?;
    let version = bytes[32];
    let witness = match bytes[33] {
        0 => None,
        1 => {
            let mut offset = 34;
            let invocation = read_length_prefixed(bytes, &mut offset)?;
            let verification = read_length_prefixed(bytes, &mut offset)?;
            if offset != bytes.len() {
                return None;
            }
            Some(neo_protocol::witness::Witness::new_with_scripts(
                invocation,
                verification,
            ))
        }
        _ => return None,
    };
    let mut state_root = StateRoot::new_current(index, root_hash);
    state_root.version = version;
    state_root.witness = witness;
    Some(state_root)
}

/// Reads and strictly decodes the canonical state-root record at `index`.
///
/// Unlike [`StateServiceCommitHandlers::get_state_root`], this diagnostic API
/// distinguishes a missing record from malformed persisted bytes.
pub fn read_state_root_record(
    store_cache: &StoreCache,
    index: u32,
) -> Result<Option<StateRoot>, String> {
    let Some(item) = store_cache.get(&state_root_record_key(index)) else {
        return Ok(None);
    };
    deserialize_state_root_record(index, item.value())
        .map(Some)
        .ok_or_else(|| format!("malformed persisted state-root record at height {index}"))
}

/// Builds the storage key under which the validator-signed state-root record
/// for `index` is persisted.
pub(crate) fn validated_state_root_record_key(index: u32) -> StorageKey {
    StorageKey::create_with_uint32(STATE_ROOT_STORAGE_ID, PREFIX_VALIDATED_STATE_ROOT, index)
}

/// Reads and strictly decodes the validator-signed state-root record at
/// `index`, or `None` when the node has not accepted one for that height.
pub fn read_validated_state_root_record(
    store_cache: &StoreCache,
    index: u32,
) -> Result<Option<StateRoot>, String> {
    let Some(item) = store_cache.get(&validated_state_root_record_key(index)) else {
        return Ok(None);
    };
    deserialize_state_root_record(index, item.value())
        .filter(|root| root.witness.is_some())
        .map(Some)
        .ok_or_else(|| format!("malformed persisted validated state-root record at height {index}"))
}

/// Stages a verified validator-signed `StateRoot` record under
/// `PREFIX_VALIDATED_STATE_ROOT` and advances `PREFIX_VALIDATED_ROOT_INDEX`
/// when `root.index` exceeds the current persisted cursor.
pub fn stage_validated_state_root_record(
    store_cache: &StoreCache,
    root: &StateRoot,
) -> Result<(), String> {
    if root.witness.is_none() {
        return Err(format!(
            "cannot persist validated state root at height {} without witness",
            root.index
        ));
    }
    let validated_key = validated_state_root_record_key(root.index);
    let item = StorageItem::from_bytes(serialize_state_root_record(root));
    store_cache.data_cache().update(validated_key, item);

    let cursor_key = StorageKey::create(STATE_ROOT_STORAGE_ID, PREFIX_VALIDATED_ROOT_INDEX);
    let current = store_cache
        .get(&cursor_key)
        .and_then(|existing| <[u8; 8]>::try_from(existing.value()).ok())
        .map(u64::from_be_bytes);
    if current.is_none_or(|prev| prev < u64::from(root.index)) {
        store_cache.data_cache().update(
            cursor_key,
            StorageItem::from_bytes(u64::from(root.index).to_be_bytes().to_vec()),
        );
    }
    Ok(())
}

/// Reads the durable local-commit cursor (`PREFIX_LOCAL_ROOT_INDEX`) directly
/// from a raw [`neo_storage::persistence::StoreSnapshot`] without constructing
/// a `StoreCache`.
pub fn read_local_root_cursor_from_snapshot(
    snapshot: &dyn neo_storage::persistence::StoreSnapshot,
) -> Result<Option<u32>, StateServiceError> {
    let mut raw_key = [0u8; 5];
    raw_key[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
    raw_key[4] = PREFIX_LOCAL_ROOT_INDEX;
    let mut decoded: Option<Result<u32, StateServiceError>> = None;
    let found = snapshot.with_raw_value_bytes(&raw_key, &mut |raw| {
        decoded = Some(
            <[u8; 8]>::try_from(raw)
                .map_err(|_| StateServiceError::new("malformed persisted local state-root cursor"))
                .and_then(|bytes| {
                    u32::try_from(u64::from_be_bytes(bytes)).map_err(|_| {
                        StateServiceError::new(
                            "persisted local state-root cursor exceeds u32 heights",
                        )
                    })
                }),
        );
    });
    if !found {
        return Ok(None);
    }
    decoded.transpose()
}

/// Reads the durable local-commit cursor (`PREFIX_LOCAL_ROOT_INDEX`).
///
/// The cursor is advanced only inside a block commit, so it names the highest
/// height whose backing block exists locally.
pub fn read_local_root_cursor(store_cache: &StoreCache) -> Result<Option<u32>, StateServiceError> {
    let key = StorageKey::create(STATE_ROOT_STORAGE_ID, PREFIX_LOCAL_ROOT_INDEX);
    let Some(item) = store_cache.get(&key) else {
        return Ok(None);
    };
    let bytes: [u8; 8] = item
        .value()
        .try_into()
        .map_err(|_| StateServiceError::new("malformed persisted local state-root cursor"))?;
    let index = u32::try_from(u64::from_be_bytes(bytes)).map_err(|_| {
        StateServiceError::new("persisted local state-root cursor exceeds u32 heights")
    })?;
    Ok(Some(index))
}

/// Reads a `u32` little-endian length followed by that many bytes.
fn read_length_prefixed(bytes: &[u8], offset: &mut usize) -> Option<Vec<u8>> {
    if *offset + 4 > bytes.len() {
        return None;
    }
    let len = u32::from_le_bytes([
        bytes[*offset],
        bytes[*offset + 1],
        bytes[*offset + 2],
        bytes[*offset + 3],
    ]) as usize;
    *offset += 4;
    if *offset + len > bytes.len() {
        return None;
    }
    let data = bytes[*offset..*offset + len].to_vec();
    *offset += len;
    Some(data)
}

#[derive(Default)]
pub(super) struct TrieCommitState {
    pub(super) current_root: Option<UInt256>,
    pub(super) current_root_index: Option<u32>,
    pub(super) current_root_node: Option<neo_mpt::Node>,
    pub(super) pending_state_root: Option<StateRoot>,
    pub(super) pending_root_node: Option<neo_mpt::Node>,
    pub(super) pending_folded_span_detached: bool,
    pub(super) scratch: MptScratch,
    pub(super) changes_scratch: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    pub(super) highest_persisted_root_index: Option<u32>,
    pub(super) root_horizon_initialized: bool,
    pub(super) blocks_since_dehydration: usize,
    pub(super) node_cache: Option<Arc<GlobalNodeCache>>,
}

/// Reverse delta staged for one pending block before `committed` finalizes it.
type PendingUndoBlock = (u32, UInt256, UInt256, Vec<(Vec<u8>, Option<Vec<u8>>)>);

/// Handles state service commit operations during block processing.
///
/// This handler computes and persists state roots for each committed block,
/// enabling state proof verification and light client support.
///
/// # Architecture
/// - `blockchain_committing_handler`: Computes state root from the block's
///   storage changes before commit
/// - `blockchain_committed_handler`: Persists state root and emits notification
///   after commit
/// - `commit_block`: Direct commit interface for explicit state root computation
/// - `rollback`: Reverts uncommitted state changes
/// - `recover_from_storage`: Re-seeds the trie baseline after a restart
#[derive(Clone)]
pub struct StateServiceCommitHandlers {
    /// Store cache for state root persistence
    store_cache: Arc<StoreCache>,
    /// Whether state root tracking is enabled (shared across clones so
    /// temporary bootstrap verifiers can be silenced after sync finishes).
    state_root_enabled: Arc<AtomicBool>,
    /// `true`: archive hash-addressed MPT (`0xf0`); `false`: pruned path-addressed MPT (`0xf1`).
    full_state: bool,
    /// Pending and committed MPT root metadata & structural-sharing baselines.
    trie_state: Arc<Mutex<TrieCommitState>>,
    /// Contract storage changes staged by the committing phase. Consumed by
    /// the committed phase together with the pending state root and cleared
    /// by rollback, so an abandoned block never leaks its changeset.
    pending_changes: Arc<Mutex<Option<Arc<Vec<(Vec<u8>, Option<Vec<u8>>)>>>>>,
    /// Lock-free gate tracking whether `pending_changes` may hold an entry.
    has_pending_changes: Arc<AtomicBool>,
    /// Content-addressed MPT node store shared by every trie this handler builds
    node_store: Arc<TrieNodeStore>,
    /// Shared across clones so an offline A/B switch has one consistent value.
    node_cache_enabled: Arc<AtomicBool>,
    /// Optional observer notified whenever a validated root is persisted
    event_sink: Option<Arc<dyn Fn(ValidatedRootPersisted) + Send + Sync>>,
    /// Optional diagnostic sink shared with clones of this handler.
    profile_sink: Arc<Mutex<Option<StateRootProfileSink>>>,
    /// Lock-free gate tracking whether `profile_sink` is attached.
    has_profile_sink: Arc<AtomicBool>,
    /// Bounded in-memory reverse-delta ring used by pruned (`full_state = false`)
    /// proof endpoints to serve recent historical roots without disk refcounts.
    undo_ring: Arc<crate::state_service::undo_ring::StateUndoRing>,
    /// Optional durable append-only reverse-changeset store replacing `0xf0`
    /// hash-keyed RC MPT nodes for historical archive state reconstruction.
    flat_history:
        Arc<Mutex<Option<Arc<neo_storage::persistence::providers::static_file::FlatHistoryStore>>>>,
    /// Lock-free gate tracking whether `flat_history` is attached.
    has_flat_history: Arc<AtomicBool>,
    /// Reverse deltas staged for the currently pending block until `committed`.
    pending_undo: Arc<Mutex<Option<PendingUndoBlock>>>,
    /// Active physical write-back batch nesting depth for coalescing flat-history writes.
    flat_history_batch_depth: Arc<std::sync::atomic::AtomicUsize>,
    /// Coalesced flat-history reverse-changeset records accumulated during a physical batch.
    pending_batch_flat_history:
        Arc<Mutex<Vec<neo_storage::persistence::providers::static_file::FlatHistoryRecord>>>,
    /// Optional non-blocking Stage-B MPT worker pipeline (`--state-root-async`).
    async_pipeline:
        Arc<Mutex<Option<Arc<crate::state_service::async_pipeline::AsyncStateRootPipeline>>>>,
    /// Lock-free gate tracking whether `async_pipeline` is enabled.
    has_async_pipeline: Arc<AtomicBool>,
    /// Lock-free mirror of `AsyncStateRootConfig::fold_batch_roots`.
    async_folds_batch_roots: Arc<AtomicBool>,
    /// Lock-free mirror of `AsyncStateRootConfig::journal_changesets`.
    async_journals_changesets: Arc<AtomicBool>,
    /// When `true` (offline `.acc` fast-sync with explicit checkpoint barriers),
    /// skips writing and deleting per-block `0xf5` crash-recovery journal rows.
    async_fast_sync_skip_journal: Arc<AtomicBool>,
    /// Block changeset staged during committing while `async_pipeline` is enabled.
    pending_async_work: Arc<Mutex<Option<crate::state_service::async_pipeline::AsyncBlockWork>>>,
    /// Active physical write-back batch nesting depth for deferring async MPT submission
    /// until Stage A's physical store commit completes.
    async_batch_depth: Arc<std::sync::atomic::AtomicUsize>,
    /// Coalesced Stage-A block changesets buffered until `finish_async_batch(true)`.
    pending_batch_async_work: Arc<Mutex<Vec<crate::state_service::async_pipeline::AsyncBlockWork>>>,
    /// When `true` in pruned mode (`full_state = false`) without sinks/flat-history/async,
    /// per-block MPT updates are deferred during deep catch-up and rebuilt bottom-up near tip.
    catchup_defer_mpt: Arc<AtomicBool>,
    /// Tracks whether at least one block skipped MPT updates under `catchup_defer_mpt`.
    catchup_deferred_dirty: Arc<AtomicBool>,
}

impl std::fmt::Debug for StateServiceCommitHandlers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateServiceCommitHandlers")
            .field(
                "state_root_enabled",
                &self.state_root_enabled.load(Ordering::Relaxed),
            )
            .field("full_state", &self.full_state)
            .field(
                "catchup_defer_mpt",
                &self.catchup_defer_mpt.load(Ordering::Relaxed),
            )
            .field("current_root", &self.current_root_hash())
            .finish_non_exhaustive()
    }
}
