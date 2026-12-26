//! State proofs over the canonical state-service trie.
//!
//! Mirrors the proof methods of `Neo.Plugins.StateService.StatePlugin`
//! (`GetProof`, `VerifyProof`, `GetState`). A proof is served for one storage
//! key of one contract at one state root; the contract id is resolved
//! historically from the same trie, so a root that predates a redeployment is
//! answered with the id that was valid at that height.
//!
//! In archive mode (`full_state = true`, hash-addressed `0xf0` trie), every
//! persisted historical root stays provable. In pruned mode (`full_state = false`,
//! path-addressed `0xf1` trie), only the current committed root is provable and
//! older roots fail closed with [`StateProofError::UnknownStateRoot`].
//!
//! The wire format lives in [`neo_mpt::StateProof`] so clients can
//! verify proofs without depending on this crate.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, OnceLock};

use neo_execution::NativeContract;
use neo_execution::contract_management::ContractManagement;
use neo_mpt::raw_proof::{
    raw_hash_get, raw_hash_proof_encoded, raw_path_get, raw_path_proof_encoded,
    raw_path_root_matches,
};
use neo_mpt::{MptResult, MptStoreSnapshot, PathTrie, StateProof, Trie, TrieEntry, node_key};
use neo_primitives::{UInt160, UInt256};
use neo_storage::persistence::StoreCache;
use neo_storage::types::StorageKey;
use parking_lot::RwLock;

/// Pure cryptographic cache mapping `(root_hash, contract_script_hash) -> Option<contract_id>`.
///
/// Because `root_hash` cryptographically commits to the entire contract state trie,
/// `ContractManagement[script_hash].id` at a given `root_hash` is mathematically immutable.
const MAX_CONTRACT_ID_AT_ROOT_CACHE: usize = 512;

thread_local! {
    static TLS_CONTRACT_ID_AT_ROOT: std::cell::Cell<Option<(UInt256, UInt160, Option<i32>)>> =
        const { std::cell::Cell::new(None) };
}

fn contract_id_at_root_cache() -> &'static RwLock<HashMap<(UInt256, UInt160), Option<i32>>> {
    static CACHE: OnceLock<RwLock<HashMap<(UInt256, UInt160), Option<i32>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::with_capacity(64)))
}

#[inline]
fn cached_contract_id_at_root(root_hash: UInt256, script_hash: UInt160) -> Option<Option<i32>> {
    if let Ok(Some((r, s, id))) = TLS_CONTRACT_ID_AT_ROOT.try_with(std::cell::Cell::get)
        && r == root_hash
        && s == script_hash
    {
        return Some(id);
    }
    let hit = contract_id_at_root_cache()
        .read()
        .get(&(root_hash, script_hash))
        .copied();
    if let Some(id) = hit {
        let _ = TLS_CONTRACT_ID_AT_ROOT.try_with(|c| c.set(Some((root_hash, script_hash, id))));
    }
    hit
}

#[inline]
fn store_contract_id_at_root(root_hash: UInt256, script_hash: UInt160, id: Option<i32>) {
    let _ = TLS_CONTRACT_ID_AT_ROOT.try_with(|c| c.set(Some((root_hash, script_hash, id))));
    let mut guard = contract_id_at_root_cache().write();
    if guard.len() >= MAX_CONTRACT_ID_AT_ROOT_CACHE
        && !guard.contains_key(&(root_hash, script_hash))
    {
        guard.clear();
    }
    guard.insert((root_hash, script_hash), id);
}

#[inline]
fn build_raw_storage_key_inline(
    contract_id: i32,
    key: &[u8],
    stack_buf: &mut [u8; neo_mpt::MAX_PROOF_KEY_BYTES],
) -> Result<usize, StateProofError> {
    let total = key.len().saturating_add(4);
    if total > neo_mpt::MAX_PROOF_KEY_BYTES {
        return Err(StateProofError::InvalidKey);
    }
    stack_buf[..4].copy_from_slice(&contract_id.to_le_bytes());
    stack_buf[4..total].copy_from_slice(key);
    Ok(total)
}

/// Fast zero-`Node` direct lookup or proof build against persisted `[0xf1]` / `[0xf0]`
/// trie nodes in `store_cache`. Returns `Ok(None)` only when `root_hash` is not
/// directly present in `store_cache` (so callers can fall back to `StateUndoRing`
/// or `FlatHistoryStore`).
fn try_direct_raw_query(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
    want_proof: bool,
) -> Result<Option<Vec<u8>>, StateProofError> {
    let reader = TrieNodeReader::new(store_cache);
    try_direct_raw_query_with_reader(&reader, root_hash, script_hash, key, tip_root, want_proof)
}

/// Fast zero-`StoreCache` direct proof build over a pinned
/// [`neo_storage::persistence::StoreSnapshot`].
///
/// Returns `Ok(Some(proof_bytes))` when `root_hash` is directly stored in the
/// snapshot's `[0xf1]` path trie or `[0xf0]` archive trie, or `Ok(None)` when
/// historical undo-ring / flat-history replay is required.
pub fn try_direct_get_proof_from_snapshot(
    snapshot: &dyn neo_storage::persistence::StoreSnapshot,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
) -> Result<Option<Vec<u8>>, StateProofError> {
    let reader = DirectSnapshotNodeReader::new(snapshot);
    try_direct_raw_query_with_reader(&reader, root_hash, script_hash, key, tip_root, true)
}

/// Fast zero-snapshot direct proof build over a
/// [`neo_storage::persistence::ConsistentRawReader`].
pub fn try_direct_get_proof_from_consistent_reader(
    raw_reader: &dyn neo_storage::persistence::ConsistentRawReader,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
) -> Result<Option<Vec<u8>>, StateProofError> {
    let reader = DirectConsistentNodeReader::new(raw_reader);
    try_direct_raw_query_with_reader(&reader, root_hash, script_hash, key, tip_root, true)
}

/// Fast zero-`StoreCache` direct state value lookup over a pinned
/// [`neo_storage::persistence::StoreSnapshot`].
///
/// Returns `Ok(Some(value_bytes))` when `root_hash` is directly stored in the
/// snapshot's `[0xf1]` path trie or `[0xf0]` archive trie, or `Ok(None)` when
/// historical undo-ring / flat-history replay is required.
pub fn try_direct_get_state_from_snapshot(
    snapshot: &dyn neo_storage::persistence::StoreSnapshot,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
) -> Result<Option<Vec<u8>>, StateProofError> {
    let reader = DirectSnapshotNodeReader::new(snapshot);
    try_direct_raw_query_with_reader(&reader, root_hash, script_hash, key, tip_root, false)
}

/// Fast zero-snapshot direct state value lookup over a
/// [`neo_storage::persistence::ConsistentRawReader`].
pub fn try_direct_get_state_from_consistent_reader(
    raw_reader: &dyn neo_storage::persistence::ConsistentRawReader,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
) -> Result<Option<Vec<u8>>, StateProofError> {
    let reader = DirectConsistentNodeReader::new(raw_reader);
    try_direct_raw_query_with_reader(&reader, root_hash, script_hash, key, tip_root, false)
}

fn try_direct_raw_query_with_reader<R: MptStoreSnapshot>(
    reader: &R,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
    want_proof: bool,
) -> Result<Option<Vec<u8>>, StateProofError> {
    if key.len().saturating_add(4) > neo_mpt::MAX_PROOF_KEY_BYTES {
        return Err(StateProofError::InvalidKey);
    }
    if root_hash.is_zero() {
        return Ok(None);
    }
    let prefer_path = tip_root == Some(root_hash);

    // Helper: resolve contract_id via raw lookup in either path (`is_path = true`)
    // or hash (`is_path = false`) trie, using the pure `(root_hash, script_hash)` cache.
    let resolve_id_and_query = |is_path: bool| -> Result<Option<Vec<u8>>, StateProofError> {
        let mut key_buf = [0u8; neo_mpt::MAX_PROOF_KEY_BYTES];
        if let Some(cached_opt) = cached_contract_id_at_root(root_hash, *script_hash) {
            let Some(contract_id) = cached_opt else {
                // Confirm the root exists in this store before claiming UnknownContract.
                let root_present = if is_path {
                    raw_path_root_matches(reader, root_hash).map_err(StateProofError::storage)?
                } else {
                    reader
                        .with_node_bytes(neo_mpt::NODE_KEY_PREFIX, &root_hash, &mut |_| {})
                        .map_err(StateProofError::storage)?
                };
                return if root_present {
                    Err(StateProofError::UnknownContract)
                } else {
                    Ok(None)
                };
            };
            let key_len = build_raw_storage_key_inline(contract_id, key, &mut key_buf)?;
            let res = match (is_path, want_proof) {
                (true, true) => raw_path_proof_encoded(reader, root_hash, &key_buf[..key_len]),
                (true, false) => raw_path_get(reader, root_hash, &key_buf[..key_len]),
                (false, true) => raw_hash_proof_encoded(reader, root_hash, &key_buf[..key_len]),
                (false, false) => raw_hash_get(reader, root_hash, &key_buf[..key_len]),
            }
            .map_err(StateProofError::storage)?;
            return match res {
                None => Ok(None),
                Some(Some(bytes)) => Ok(Some(bytes)),
                Some(None) => Err(StateProofError::UnknownStorageItem),
            };
        }

        let contract_key = StorageKey::create_with_uint160(
            ContractManagement::new().id(),
            CONTRACT_STATE_PREFIX,
            script_hash,
        );
        let contract_raw_key = contract_key.to_array();
        let contract_lookup = if is_path {
            raw_path_get(reader, root_hash, &contract_raw_key)
        } else {
            raw_hash_get(reader, root_hash, &contract_raw_key)
        }
        .map_err(StateProofError::storage)?;
        let Some(contract_state_opt) = contract_lookup else {
            return Ok(None);
        };
        let contract_id = contract_state_opt
            .as_deref()
            .and_then(ContractManagement::decode_contract_id_from_state_bytes);
        store_contract_id_at_root(root_hash, *script_hash, contract_id);
        let Some(contract_id) = contract_id else {
            return Err(StateProofError::UnknownContract);
        };

        let key_len = build_raw_storage_key_inline(contract_id, key, &mut key_buf)?;
        let res = match (is_path, want_proof) {
            (true, true) => raw_path_proof_encoded(reader, root_hash, &key_buf[..key_len]),
            (true, false) => raw_path_get(reader, root_hash, &key_buf[..key_len]),
            (false, true) => raw_hash_proof_encoded(reader, root_hash, &key_buf[..key_len]),
            (false, false) => raw_hash_get(reader, root_hash, &key_buf[..key_len]),
        }
        .map_err(StateProofError::storage)?;
        match res {
            None => Ok(None),
            Some(Some(bytes)) => Ok(Some(bytes)),
            Some(None) => Err(StateProofError::UnknownStorageItem),
        }
    };

    let mut deferred_path_err: Option<StateProofError> = None;
    if prefer_path {
        match resolve_id_and_query(true) {
            Ok(Some(bytes)) => return Ok(Some(bytes)),
            Ok(None) => {}
            Err(err @ StateProofError::Storage(_)) => deferred_path_err = Some(err),
            Err(err) => return Err(err),
        }
    }
    if let Some(bytes) = resolve_id_and_query(false)? {
        return Ok(Some(bytes));
    }
    if let Some(err) = deferred_path_err {
        return Err(err);
    }
    if !prefer_path && let Some(bytes) = resolve_id_and_query(true)? {
        return Ok(Some(bytes));
    }
    Ok(None)
}

use crate::state_service::commit_handlers::{
    DirectConsistentNodeReader, DirectSnapshotNodeReader, TrieNodeReader, read_root_height,
};
use crate::state_service::undo_ring::{
    OverlayMptSnapshot, StateUndoRing, reconstruct_path_trie_at_root,
};
use neo_storage::persistence::providers::static_file::FlatHistoryStore;

/// Default maximum historical rollback depth replayed from [`FlatHistoryStore`]
/// in a single RPC proof/state query (fail-closed DoS guard).
pub const DEFAULT_MAX_HISTORY_REPLAY_BLOCKS: u32 = 10_000;

/// Durable flat-history fallback used when a requested historical root has aged
/// out of the in-memory [`StateUndoRing`] on a pruned/flat-archive `PathTrie` node.
#[derive(Clone, Copy, Debug)]
pub struct FlatHistoryFallback<'a> {
    /// Append-only reverse-changeset store backing historical reconstruction.
    pub store: &'a FlatHistoryStore,
    /// Block height matching `tip_root`.
    pub tip_height: u32,
    /// Maximum rollback distance allowed for this query.
    pub max_replay_blocks: u32,
}

/// Storage prefix of a contract state entry under the ContractManagement
/// contract (C# `KeyBuilder(NativeContract.ContractManagement.Id, 8)`).
const CONTRACT_STATE_PREFIX: u8 = 8;

/// Failure of a state proof lookup or verification.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StateProofError {
    /// No trie is stored under the requested root hash.
    UnknownStateRoot,
    /// The root is a valid committed historical state root whose trie nodes
    /// were pruned and lie outside the retained undo/history replay window
    /// (maps to C# StateService `-606 UnsupportedState`).
    UnsupportedState,
    /// The root predates the contract or the script hash is unknown.
    UnknownContract,
    /// The contract has no value stored under the requested key.
    UnknownStorageItem,
    /// The requested storage key is longer than the trie allows.
    InvalidKey,
    /// The proof bytes are not a valid StateService proof.
    MalformedProof,
    /// The proof does not hash-link to the root or does not contain the key.
    InvalidProof,
    /// The trie could not be read.
    Storage(String),
}

impl StateProofError {
    fn storage(error: impl fmt::Display) -> Self {
        Self::Storage(error.to_string())
    }
}

impl fmt::Display for StateProofError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownStateRoot => write!(f, "unknown state root"),
            Self::UnsupportedState => write!(f, "old state not supported"),
            Self::UnknownContract => write!(f, "unknown contract"),
            Self::UnknownStorageItem => write!(f, "unknown storage item"),
            Self::InvalidKey => write!(f, "invalid storage key"),
            Self::MalformedProof => write!(f, "malformed state proof"),
            Self::InvalidProof => write!(f, "invalid state proof"),
            Self::Storage(message) => write!(f, "state trie read failed: {message}"),
        }
    }
}

impl std::error::Error for StateProofError {}

/// Builds a state proof for one storage key, encoded in the StateService wire
/// format (the payload `getproof` returns base64-encoded).
///
/// # Errors
///
/// Returns [`StateProofError::UnknownStateRoot`] when no trie is stored under
/// `root_hash`, [`StateProofError::UnknownContract`] when the root does not
/// know `script_hash`, [`StateProofError::UnknownStorageItem`] when the key is
/// absent and [`StateProofError::InvalidKey`] for an oversized key.
pub fn get_proof(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
) -> Result<Vec<u8>, StateProofError> {
    if let Some(proof) = try_direct_raw_query(store_cache, root_hash, script_hash, key, None, true)?
    {
        return Ok(proof);
    }
    let mut trie = open_trie(store_cache, root_hash)?;
    get_proof_from_trie(&mut trie, script_hash, key)
}

/// Variant of [`get_proof`] that falls back to a pruned-mode [`StateUndoRing`]
/// when `root_hash` is inside the most recent `K` blocks of `tip_root`.
pub fn get_proof_with_undo(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
    undo_ring: Option<&StateUndoRing>,
) -> Result<Vec<u8>, StateProofError> {
    get_proof_with_history(
        store_cache,
        root_hash,
        script_hash,
        key,
        tip_root,
        undo_ring,
        None,
    )
}

/// Variant of [`get_proof_with_undo`] that also falls back to a durable
/// [`FlatHistoryStore`] when `root_hash` lies outside the RAM undo ring.
#[allow(clippy::too_many_arguments)]
pub fn get_proof_with_history(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
    undo_ring: Option<&StateUndoRing>,
    flat_history: Option<FlatHistoryFallback<'_>>,
) -> Result<Vec<u8>, StateProofError> {
    if let Some(proof) =
        try_direct_raw_query(store_cache, root_hash, script_hash, key, tip_root, true)?
    {
        return Ok(proof);
    }
    let mut trie =
        open_trie_with_undo_and_history(store_cache, root_hash, tip_root, undo_ring, flat_history)?;
    get_proof_from_trie(&mut trie, script_hash, key)
}

fn get_proof_from_trie(
    trie: &mut ProofTrie<'_>,
    script_hash: &UInt160,
    key: &[u8],
) -> Result<Vec<u8>, StateProofError> {
    let storage_key = resolve_storage_key_in_trie(trie, script_hash, key)?;
    let raw_key = storage_key.to_array();
    trie.try_get_proof_encoded(&raw_key)
        .map_err(StateProofError::storage)?
        .ok_or(StateProofError::UnknownStorageItem)
}

/// Maximum number of key/value pairs returned by a single [`find_states`] query.
pub const MAX_FIND_STATES_RESULTS: usize = 100;

/// Paginated prefix-scan result returned by [`find_states`] (mirrors C# `FoundStates`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundStates {
    /// Matching storage `(key, value)` pairs with the 4-byte contract id prefix stripped.
    pub results: Vec<(Vec<u8>, Vec<u8>)>,
    /// Encoded [`StateProof`] for the first result when `results` is non-empty.
    pub first_proof: Option<Vec<u8>>,
    /// Encoded [`StateProof`] for the last result when `results.len() > 1`.
    pub last_proof: Option<Vec<u8>>,
    /// Whether additional entries existed beyond the requested page limit.
    pub truncated: bool,
}

/// Scans contract storage entries at `root_hash` matching `prefix`, optionally
/// resuming strictly after `from`, returning up to `count` entries (capped at
/// [`MAX_FIND_STATES_RESULTS`]) alongside first/last MPT state proofs.
///
/// # Errors
///
/// Returns [`StateProofError::InvalidKey`] when `prefix` or `from` exceeds the
/// trie key limit or when non-empty `from` does not start with `prefix`,
/// [`StateProofError::UnknownStateRoot`] when `root_hash` is absent, and
/// [`StateProofError::UnknownContract`] when `script_hash` was not deployed at
/// that root.
pub fn find_states(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    prefix: &[u8],
    from: &[u8],
    count: usize,
) -> Result<FoundStates, StateProofError> {
    find_states_with_undo(
        store_cache,
        root_hash,
        script_hash,
        prefix,
        from,
        count,
        None,
        None,
    )
}

/// Variant of [`find_states`] that falls back to a pruned-mode [`StateUndoRing`]
/// when `root_hash` is inside the most recent `K` blocks of `tip_root`.
#[allow(clippy::too_many_arguments)]
pub fn find_states_with_undo(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    prefix: &[u8],
    from: &[u8],
    count: usize,
    tip_root: Option<UInt256>,
    undo_ring: Option<&StateUndoRing>,
) -> Result<FoundStates, StateProofError> {
    find_states_with_history(
        store_cache,
        root_hash,
        script_hash,
        prefix,
        from,
        count,
        tip_root,
        undo_ring,
        None,
    )
}

/// Variant of [`find_states_with_undo`] that also falls back to a durable
/// [`FlatHistoryStore`] when `root_hash` lies outside the RAM undo ring.
#[allow(clippy::too_many_arguments)]
pub fn find_states_with_history(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    prefix: &[u8],
    from: &[u8],
    count: usize,
    tip_root: Option<UInt256>,
    undo_ring: Option<&StateUndoRing>,
    flat_history: Option<FlatHistoryFallback<'_>>,
) -> Result<FoundStates, StateProofError> {
    if prefix.len().saturating_add(4) > neo_mpt::MAX_PROOF_KEY_BYTES
        || from.len().saturating_add(4) > neo_mpt::MAX_PROOF_KEY_BYTES
        || (!from.is_empty() && !from.starts_with(prefix))
    {
        return Err(StateProofError::InvalidKey);
    }

    let mut trie =
        open_trie_with_undo_and_history(store_cache, root_hash, tip_root, undo_ring, flat_history)?;
    let prefix_key = resolve_storage_key_in_trie(&mut trie, script_hash, prefix)?.to_array();
    let contract_id_bytes: [u8; 4] = prefix_key[..4]
        .try_into()
        .map_err(|_| StateProofError::InvalidKey)?;
    let contract_id = i32::from_le_bytes(contract_id_bytes);
    let from_key = if from.is_empty() {
        None
    } else {
        Some(StorageKey::new(contract_id, from.to_vec()).to_array())
    };

    let limit = count.min(MAX_FIND_STATES_RESULTS);
    let mut entries = trie
        .find_limited(
            &prefix_key,
            from_key.as_deref(),
            Some(limit.saturating_add(1)),
        )
        .map_err(StateProofError::storage)?;
    let truncated = entries.len() > limit;
    entries.truncate(limit);

    let first_proof = if let Some(first) = entries.first() {
        Some(
            trie.try_get_proof_encoded(&first.key)
                .map_err(StateProofError::storage)?
                .ok_or(StateProofError::UnknownStorageItem)?,
        )
    } else {
        None
    };

    let last_proof = if entries.len() > 1
        && let Some(last) = entries.last()
    {
        Some(
            trie.try_get_proof_encoded(&last.key)
                .map_err(StateProofError::storage)?
                .ok_or(StateProofError::UnknownStorageItem)?,
        )
    } else {
        None
    };

    let results = entries
        .into_iter()
        .map(|entry| {
            let suffix = if entry.key.len() >= 4 {
                entry.key[4..].to_vec()
            } else {
                entry.key
            };
            (suffix, entry.value)
        })
        .collect();

    Ok(FoundStates {
        results,
        first_proof,
        last_proof,
        truncated,
    })
}

/// Reads one storage value straight from the trie at `root_hash` (the payload
/// `getstate` returns base64-encoded).
///
/// # Errors
///
/// Returns the same errors as [`get_proof`].
pub fn get_state(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
) -> Result<Vec<u8>, StateProofError> {
    if let Some(value) =
        try_direct_raw_query(store_cache, root_hash, script_hash, key, None, false)?
    {
        return Ok(value);
    }
    let mut trie = open_trie(store_cache, root_hash)?;
    let storage_key = resolve_storage_key_in_trie(&mut trie, script_hash, key)?;
    trie.get(&storage_key.to_array())
        .map_err(StateProofError::storage)?
        .ok_or(StateProofError::UnknownStorageItem)
}

/// Variant of [`get_state`] that falls back to a pruned-mode [`StateUndoRing`]
/// when `root_hash` is inside the most recent `K` blocks of `tip_root`.
pub fn get_state_with_undo(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
    undo_ring: Option<&StateUndoRing>,
) -> Result<Vec<u8>, StateProofError> {
    get_state_with_history(
        store_cache,
        root_hash,
        script_hash,
        key,
        tip_root,
        undo_ring,
        None,
    )
}

/// Variant of [`get_state_with_undo`] that also falls back to a durable
/// [`FlatHistoryStore`] when `root_hash` lies outside the RAM undo ring.
#[allow(clippy::too_many_arguments)]
pub fn get_state_with_history(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
    undo_ring: Option<&StateUndoRing>,
    flat_history: Option<FlatHistoryFallback<'_>>,
) -> Result<Vec<u8>, StateProofError> {
    if let Some(value) =
        try_direct_raw_query(store_cache, root_hash, script_hash, key, tip_root, false)?
    {
        return Ok(value);
    }
    let mut trie =
        open_trie_with_undo_and_history(store_cache, root_hash, tip_root, undo_ring, flat_history)?;
    let storage_key = resolve_storage_key_in_trie(&mut trie, script_hash, key)?;
    trie.get(&storage_key.to_array())
        .map_err(StateProofError::storage)?
        .ok_or(StateProofError::UnknownStorageItem)
}

/// Reads both the storage value and its encoded [`StateProof`] in a single
/// trie open / history-replay pass (avoiding double `FlatHistoryStore` replay
/// for `experimental_getstoragewithproof`).
#[allow(clippy::too_many_arguments)]
pub fn get_state_and_proof_with_history(
    store_cache: &StoreCache,
    root_hash: UInt256,
    script_hash: &UInt160,
    key: &[u8],
    tip_root: Option<UInt256>,
    undo_ring: Option<&StateUndoRing>,
    flat_history: Option<FlatHistoryFallback<'_>>,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), StateProofError> {
    let mut trie =
        open_trie_with_undo_and_history(store_cache, root_hash, tip_root, undo_ring, flat_history)?;
    let storage_key = resolve_storage_key_in_trie(&mut trie, script_hash, key)?;
    let raw_key = storage_key.to_array();
    let Some(value) = trie.get(&raw_key).map_err(StateProofError::storage)? else {
        return Ok((None, None));
    };
    let proof = trie
        .try_get_proof_encoded(&raw_key)
        .map_err(StateProofError::storage)?;
    Ok((Some(value), proof))
}

/// Verifies a StateService wire-format proof against `root_hash` and returns
/// the proven value (the payload `verifyproof` returns base64-encoded).
///
/// Verification is self-contained: it needs no store, only the proof nodes.
///
/// # Errors
///
/// Returns [`StateProofError::MalformedProof`] when the bytes do not decode
/// and [`StateProofError::InvalidProof`] when they do not prove a value under
/// `root_hash`.
pub fn verify_proof(root_hash: UInt256, proof: &[u8]) -> Result<Vec<u8>, StateProofError> {
    let decoded =
        StateProof::decode_borrowed(proof).map_err(|_| StateProofError::MalformedProof)?;
    decoded
        .verify(root_hash)
        .map_err(|_| StateProofError::InvalidProof)
}

/// Zero-copy counterpart of [`verify_proof`] passing the proven leaf value slice
/// directly to `on_value` without allocating an owned `Vec<u8>`.
pub fn verify_proof_with<R>(
    root_hash: UInt256,
    proof: &[u8],
    on_value: impl FnOnce(&[u8]) -> R,
) -> Result<R, StateProofError> {
    let decoded =
        StateProof::decode_borrowed(proof).map_err(|_| StateProofError::MalformedProof)?;
    decoded
        .verify_with(root_hash, on_value)
        .map_err(|_| StateProofError::InvalidProof)
}

/// Read-only view over either an archive hash-addressed trie (`0xf0`), a
/// pruned path-addressed trie (`0xf1`), or an in-memory undo overlay matching
/// a recent historical `root_hash`.
enum ProofTrie<'a> {
    Hash(Trie<TrieNodeReader<'a>>),
    Path(PathTrie<TrieNodeReader<'a>>),
    UndoPath(PathTrie<OverlayMptSnapshot<TrieNodeReader<'a>>>),
}

impl ProofTrie<'_> {
    fn get(&mut self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        match self {
            Self::Hash(t) => t.get(key),
            Self::Path(t) => t.get(key),
            Self::UndoPath(t) => t.get(key),
        }
    }

    fn try_get_proof_encoded(&mut self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        match self {
            Self::Hash(t) => t.try_get_proof_encoded(key),
            Self::Path(t) => t.try_get_proof_encoded(key),
            Self::UndoPath(t) => t.try_get_proof_encoded(key),
        }
    }

    fn find_limited(
        &mut self,
        prefix: &[u8],
        from: Option<&[u8]>,
        max_results: Option<usize>,
    ) -> MptResult<Vec<TrieEntry>> {
        match self {
            Self::Hash(t) => t.find_limited(prefix, from, max_results),
            Self::Path(t) => t.find_limited(prefix, from, max_results),
            Self::UndoPath(t) => t.find_limited(prefix, from, max_results),
        }
    }
}

/// Opens the trie stored under `root_hash` (supporting both archive hash-based
/// `0xf0` tries and pruned path-based `0xf1` tries), refusing a root this node
/// has no nodes for instead of failing later with an unresolved hash.
fn open_trie(
    store_cache: &StoreCache,
    root_hash: UInt256,
) -> Result<ProofTrie<'_>, StateProofError> {
    open_trie_with_undo_and_history(store_cache, root_hash, None, None, None)
}

fn open_trie_with_undo_and_history<'a>(
    store_cache: &'a StoreCache,
    root_hash: UInt256,
    tip_root: Option<UInt256>,
    undo_ring: Option<&StateUndoRing>,
    flat_history: Option<FlatHistoryFallback<'_>>,
) -> Result<ProofTrie<'a>, StateProofError> {
    let reader = Arc::new(TrieNodeReader::new(store_cache));
    // On pruned (`PathTrie`, `0xf1`) nodes querying the current tip root, check
    // `[0xf1]` first to avoid a guaranteed `0xf0` hash-node store miss on every RPC.
    // Defer any `[0xf1]` decode error until after `0xf0` misses so a stale corrupt
    // `[0xf1]` remnant can never break an archive `0xf0` node.
    let prefer_path = tip_root == Some(root_hash);
    let mut deferred_path_err: Option<StateProofError> = None;
    if prefer_path {
        match PathTrie::open_verified(Arc::clone(&reader), root_hash) {
            Ok(Some(path_trie)) => return Ok(ProofTrie::Path(path_trie)),
            Ok(None) => {}
            Err(err) => deferred_path_err = Some(StateProofError::storage(err)),
        }
    }
    if let Some(root_bytes) = reader
        .try_get(&node_key(&root_hash))
        .map_err(StateProofError::storage)?
    {
        let mut mr = neo_primitives::codec::MemoryReader::new(&root_bytes);
        if let Ok(mut root_node) =
            <neo_mpt::Node as neo_primitives::codec::Serializable>::deserialize(&mut mr)
            && mr.position() == root_bytes.len()
            && !matches!(
                root_node.node_type,
                neo_mpt::NodeType::HashNode | neo_mpt::NodeType::Empty
            )
        {
            root_node.clear_dirty();
            root_node.set_cached_hash(root_hash);
            return Ok(ProofTrie::Hash(Trie::new_with_root_node(
                reader, root_node, true, None,
            )));
        }
        return Ok(ProofTrie::Hash(Trie::new(reader, Some(root_hash), true)));
    }
    if let Some(err) = deferred_path_err {
        return Err(err);
    }
    if !prefer_path
        && let Some(path_trie) = PathTrie::open_verified(Arc::clone(&reader), root_hash)
            .map_err(StateProofError::storage)?
    {
        return Ok(ProofTrie::Path(path_trie));
    }
    if let (Some(tip), Some(ring)) = (tip_root, undo_ring)
        && let Some(ops) = ring.rollback_ops_for_root(tip, root_hash)
        && let Some(undo_trie) =
            reconstruct_path_trie_at_root(Arc::clone(&reader), tip, root_hash, &ops)
                .map_err(StateProofError::storage)?
    {
        return Ok(ProofTrie::UndoPath(undo_trie));
    }
    if let (Some(tip), Some(history)) = (tip_root, flat_history)
        && let Some(target_height) = read_root_height(store_cache, &root_hash)
        && target_height <= history.tip_height
        && history.tip_height - target_height <= history.max_replay_blocks
        && let Ok((computed_root, ops)) =
            history
                .store
                .collect_rollback_ops(history.tip_height, target_height, tip.to_array())
        && computed_root == root_hash.to_array()
        && let Some(undo_trie) = reconstruct_path_trie_at_root(reader, tip, root_hash, &ops)
            .map_err(StateProofError::storage)?
    {
        return Ok(ProofTrie::UndoPath(undo_trie));
    }
    if read_root_height(store_cache, &root_hash).is_some() {
        return Err(StateProofError::UnsupportedState);
    }
    Err(StateProofError::UnknownStateRoot)
}

/// Resolves the contract id of `script_hash` inside an already-opened `trie`
/// and builds the trie key of the requested storage item.
fn resolve_storage_key_in_trie(
    trie: &mut ProofTrie<'_>,
    script_hash: &UInt160,
    key: &[u8],
) -> Result<StorageKey, StateProofError> {
    // The 4-byte little-endian contract id precedes the key inside the trie,
    // so `contract_id (4) + key.len()` must fit within `MAX_PROOF_KEY_BYTES`.
    if key.len().saturating_add(4) > neo_mpt::MAX_PROOF_KEY_BYTES {
        return Err(StateProofError::InvalidKey);
    }
    let contract_key = StorageKey::create_with_uint160(
        ContractManagement::new().id(),
        CONTRACT_STATE_PREFIX,
        script_hash,
    );
    let contract_state = trie
        .get(&contract_key.to_array())
        .map_err(StateProofError::storage)?
        .ok_or(StateProofError::UnknownContract)?;
    let contract_id = ContractManagement::decode_contract_id_from_state_bytes(&contract_state)
        .ok_or(StateProofError::UnknownContract)?;
    Ok(StorageKey::new(contract_id, key.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_execution::{ContractState, NefFile, manifest::ContractManifest};
    use neo_mpt::{MAX_PROOF_KEY_BYTES, MptError, Node};
    use neo_primitives::UInt160;
    use neo_storage::persistence::providers::memory_store::MemoryStore;
    use neo_storage::persistence::store::Store;
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode};
    use std::collections::HashSet;

    use crate::state_service::commit_handlers::TrieNodeStore;

    /// Id recorded for the deployed test contract.
    const TOKEN_ID: i32 = 7;
    /// Arbitrary storage prefix of the balance entry below.
    const BALANCE_PREFIX: u8 = 20;
    /// Balance value as a NEP-17 contract stores it (minimal signed integer).
    const BALANCE: &[u8] = &[0xd2, 0x04];

    fn token_hash() -> UInt160 {
        UInt160::from_bytes(&[0x42; 20]).expect("script hash")
    }

    fn balance_key() -> Vec<u8> {
        let owner = UInt160::zero();
        let mut key = vec![BALANCE_PREFIX];
        key.extend_from_slice(&owner.as_bytes());
        key
    }

    /// A deployed contract state plus one stored balance, laid out exactly as
    /// ContractManagement and a NEP-17 contract store them.
    fn entries() -> Vec<(Vec<u8>, Vec<u8>)> {
        let state = ContractState::new(
            TOKEN_ID,
            token_hash(),
            NefFile::new("neo-rs-test".to_string(), vec![OpCode::RET.byte()]),
            ContractManifest::new("proof-token".to_string()),
        );
        let contract = BinarySerializer::serialize_stack_value(
            &state.to_stack_value(),
            &ExecutionEngineLimits::default(),
        )
        .expect("serialize contract state");
        vec![
            // The trie key of a storage item is its contract id followed by the key.
            (
                StorageKey::new(
                    ContractManagement::new().id(),
                    ContractManagement::contract_storage_key(&token_hash()),
                )
                .to_array(),
                contract,
            ),
            (
                StorageKey::new(TOKEN_ID, balance_key()).to_array(),
                BALANCE.to_vec(),
            ),
        ]
    }

    /// Persists a trie holding `entries` into a memory store and returns a
    /// cache over that store together with the committed root.
    fn committed_cache(entries: Vec<(Vec<u8>, Vec<u8>)>) -> (StoreCache, UInt256) {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cache = Arc::new(StoreCache::new(Arc::clone(&store)));
        let root = {
            let mut trie = Trie::new(
                Arc::new(TrieNodeStore {
                    store_cache: Arc::clone(&cache),
                }),
                None,
                true,
            );
            for (key, value) in entries {
                trie.put(&key, &value).expect("put");
            }
            trie.commit().expect("commit");
            trie.root_hash().expect("root")
        };
        let mut cache =
            Arc::try_unwrap(cache).unwrap_or_else(|_| panic!("trie kept its store arc"));
        cache.try_commit().expect("persist");
        (StoreCache::new(store), root)
    }

    fn proof_for(cache: &StoreCache, root: UInt256) -> Vec<u8> {
        get_proof(cache, root, &token_hash(), &balance_key()).expect("proof")
    }

    #[test]
    fn round_trip_through_persisted_store() {
        let (cache, root) = committed_cache(entries());

        let proof = proof_for(&cache, root);
        assert_eq!(verify_proof(root, &proof).expect("verify"), BALANCE);
        assert_eq!(
            get_state(&cache, root, &token_hash(), &balance_key()).expect("state"),
            BALANCE
        );

        let decoded = StateProof::decode(&proof).expect("decode");
        let mut expected_key = TOKEN_ID.to_le_bytes().to_vec();
        expected_key.extend_from_slice(&balance_key());
        assert_eq!(decoded.key, expected_key);
        assert!(decoded.nodes.len() >= 2, "path has a branch and a leaf");
    }

    #[test]
    fn proof_is_bound_to_its_root() {
        let (cache, root) = committed_cache(entries());
        let proof = proof_for(&cache, root);

        // The encoded proof is self-contained: a copy verifies without the store.
        assert_eq!(verify_proof(root, &proof.clone()).expect("verify"), BALANCE);
        assert_eq!(
            verify_proof(UInt256::from([0x11; 32]), &proof),
            Err(StateProofError::InvalidProof)
        );
    }

    #[test]
    fn unknown_root_contract_and_item_are_distinguished() {
        let (cache, root) = committed_cache(entries());
        let unknown_contract = UInt160::from_bytes(&[0x99; 20]).expect("hash");

        assert_eq!(
            get_proof(
                &cache,
                UInt256::from([0x11; 32]),
                &token_hash(),
                &balance_key()
            ),
            Err(StateProofError::UnknownStateRoot)
        );
        assert_eq!(
            get_state(&cache, UInt256::zero(), &token_hash(), &balance_key()),
            Err(StateProofError::UnknownStateRoot)
        );
        assert_eq!(
            get_proof(&cache, root, &unknown_contract, &balance_key()),
            Err(StateProofError::UnknownContract)
        );
        assert_eq!(
            get_state(&cache, root, &unknown_contract, &balance_key()),
            Err(StateProofError::UnknownContract)
        );
        assert_eq!(
            get_proof(&cache, root, &token_hash(), &[0x77; 20]),
            Err(StateProofError::UnknownStorageItem)
        );
        assert_eq!(
            get_state(&cache, root, &token_hash(), &[0x77; 20]),
            Err(StateProofError::UnknownStorageItem)
        );
    }

    #[test]
    fn oversize_key_is_rejected_before_touching_the_trie() {
        let (cache, root) = committed_cache(entries());
        let key = vec![0u8; MAX_PROOF_KEY_BYTES];
        assert_eq!(
            get_proof(&cache, root, &token_hash(), &key),
            Err(StateProofError::InvalidKey)
        );
        assert_eq!(
            get_state(&cache, root, &token_hash(), &key),
            Err(StateProofError::InvalidKey)
        );
    }

    #[test]
    fn malformed_and_tampered_proofs_are_rejected() {
        let (cache, root) = committed_cache(entries());
        let proof = proof_for(&cache, root);

        assert_eq!(
            verify_proof(root, &[]),
            Err(StateProofError::MalformedProof)
        );
        assert_eq!(
            verify_proof(root, &proof[..proof.len() - 1]),
            Err(StateProofError::MalformedProof)
        );
        let mut trailing = proof.clone();
        trailing.push(0);
        assert_eq!(
            verify_proof(root, &trailing),
            Err(StateProofError::MalformedProof)
        );

        let decoded = StateProof::decode(&proof).expect("decode");
        let mut nodes = decoded.nodes.clone();
        let leaf = nodes.last_mut().expect("leaf node");
        *leaf = Node::new_leaf(b"stolen".to_vec())
            .to_array_without_reference()
            .expect("leaf");
        let mut other_key = decoded.key.clone();
        other_key[4] ^= 0x01;
        let wrong_key = StateProof::new(other_key, decoded.nodes.clone())
            .expect("proof")
            .encode();
        let tampered = StateProof::new(decoded.key, nodes).expect("proof").encode();
        assert_eq!(
            verify_proof(root, &tampered),
            Err(StateProofError::InvalidProof)
        );
        assert_eq!(
            verify_proof(root, &wrong_key),
            Err(StateProofError::InvalidProof)
        );
    }

    #[test]
    fn errors_render_their_cause() {
        assert_eq!(
            StateProofError::UnknownContract.to_string(),
            "unknown contract"
        );
        assert_eq!(
            StateProofError::storage(MptError::key("k")).to_string(),
            "state trie read failed: key error: k"
        );
    }

    #[test]
    fn find_states_paginates_and_produces_verifiable_first_and_last_proofs() {
        let mut seed = entries();
        for suffix in [b"\x20a".as_slice(), b"\x20b", b"\x20c", b"\x21z"] {
            seed.push((
                StorageKey::new(TOKEN_ID, suffix.to_vec()).to_array(),
                vec![suffix[1]],
            ));
        }
        let (cache, root) = committed_cache(seed);

        let page1 = find_states(&cache, root, &token_hash(), &[0x20], &[], 2).expect("page1");
        assert!(page1.truncated);
        assert_eq!(page1.results.len(), 2);
        assert_eq!(page1.results[0], (b"\x20a".to_vec(), vec![b'a']));
        assert_eq!(page1.results[1], (b"\x20b".to_vec(), vec![b'b']));
        let first_proof = page1.first_proof.expect("first_proof");
        let last_proof = page1.last_proof.expect("last_proof");
        assert_eq!(
            verify_proof(root, &first_proof).expect("verify first"),
            vec![b'a']
        );
        assert_eq!(
            verify_proof(root, &last_proof).expect("verify last"),
            vec![b'b']
        );

        let page2 = find_states(&cache, root, &token_hash(), &[0x20], &page1.results[1].0, 2)
            .expect("page2");
        assert!(!page2.truncated);
        assert_eq!(page2.results, vec![(b"\x20c".to_vec(), vec![b'c'])]);
        assert!(page2.first_proof.is_some());
        assert!(page2.last_proof.is_none());

        assert_eq!(
            find_states(&cache, root, &token_hash(), &[0x20], &[0x21], 10),
            Err(StateProofError::InvalidKey)
        );
    }

    #[test]
    fn pruned_path_trie_proofs_match_hash_trie_byte_for_byte_and_reject_pruned_roots() {
        let (hash_cache, hash_root) = committed_cache(entries());
        let expected_proof = proof_for(&hash_cache, hash_root);

        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cache = Arc::new(StoreCache::new(Arc::clone(&store)));
        let root1 = {
            let mut pt = PathTrie::new(Arc::new(TrieNodeStore {
                store_cache: Arc::clone(&cache),
            }));
            for (k, v) in entries() {
                pt.put(&k, &v).expect("put");
            }
            pt.commit().expect("commit");
            pt.root_hash().expect("root1")
        };
        assert_eq!(root1, hash_root);
        let mut cache = Arc::try_unwrap(cache).unwrap_or_else(|_| panic!("sole owner"));
        cache.try_commit().expect("persist path trie");

        let read_cache = StoreCache::new(Arc::clone(&store));
        let path_proof =
            get_proof(&read_cache, root1, &token_hash(), &balance_key()).expect("path proof");
        let decoded_expected = StateProof::decode(&expected_proof).expect("decode expected");
        let decoded_path = StateProof::decode(&path_proof).expect("decode path");
        assert_eq!(decoded_path.key, decoded_expected.key);
        let expected_set: HashSet<Vec<u8>> = decoded_expected.nodes.into_iter().collect();
        let path_set: HashSet<Vec<u8>> = decoded_path.nodes.into_iter().collect();
        assert_eq!(path_set, expected_set);
        assert_eq!(verify_proof(root1, &path_proof).expect("verify"), BALANCE);
        assert_eq!(
            get_state(&read_cache, root1, &token_hash(), &balance_key()).expect("state"),
            BALANCE
        );

        // Mutate the balance to a new root -> old root1 must fail closed as pruned.
        let cache2 = Arc::new(StoreCache::new(Arc::clone(&store)));
        let root2 = {
            let mut pt = PathTrie::open_verified(
                Arc::new(TrieNodeStore {
                    store_cache: Arc::clone(&cache2),
                }),
                root1,
            )
            .expect("open")
            .expect("present");
            pt.put(
                &StorageKey::new(TOKEN_ID, balance_key()).to_array(),
                &[0x99, 0x01],
            )
            .expect("update");
            pt.commit().expect("commit2");
            pt.root_hash().expect("root2")
        };
        let mut cache2 = Arc::try_unwrap(cache2).unwrap_or_else(|_| panic!("sole owner"));
        cache2.try_commit().expect("persist path trie 2");

        let read_cache2 = StoreCache::new(store);
        assert_eq!(
            get_proof(&read_cache2, root1, &token_hash(), &balance_key()),
            Err(StateProofError::UnknownStateRoot)
        );
        let proof2 = get_proof(&read_cache2, root2, &token_hash(), &balance_key()).expect("p2");
        assert_eq!(verify_proof(root2, &proof2).expect("v2"), vec![0x99, 0x01]);
    }

    #[test]
    fn flat_history_reconstructs_historical_path_trie_proofs_across_restart() {
        use crate::state_service::StateServiceCommitHandlers;
        use neo_storage::persistence::providers::static_file::StaticFileConfig;
        use neo_storage::types::StorageItem;

        let dir = std::env::temp_dir().join(format!(
            "neo_flat_history_proof_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = StaticFileConfig::default();
        let history = Arc::new(FlatHistoryStore::open(&dir, cfg, false).expect("open history"));

        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cache = Arc::new(StoreCache::new(Arc::clone(&store)));
        let handlers =
            StateServiceCommitHandlers::new_with_full_state(cache, true, false).expect("handlers");
        handlers.set_flat_history(Some(Arc::clone(&history)));

        let (contract_raw_key, contract_bytes) =
            entries().into_iter().next().expect("contract entry");
        let contract_key = StorageKey::from_bytes(&contract_raw_key);
        let bal_key = StorageKey::new(TOKEN_ID, balance_key());
        let mut roots = Vec::new();

        for height in 0u32..8 {
            let mut snap = StoreCache::new_from_snapshot(store.snapshot());
            if height == 0 {
                snap.try_add(
                    contract_key.clone(),
                    StorageItem::from_bytes(contract_bytes.clone()),
                )
                .expect("add contract");
                snap.try_add(bal_key.clone(), StorageItem::from_bytes(vec![0u8; 4]))
                    .expect("add bal");
            } else {
                snap.try_update(
                    bal_key.clone(),
                    StorageItem::from_bytes(height.to_le_bytes().to_vec()),
                )
                .expect("update bal");
            }
            let mut header = neo_protocol::payloads::Header::new();
            header.set_index(height);
            let block = neo_protocol::payloads::Block::from_parts(header, Vec::new());
            handlers
                .try_blockchain_committing_handler(None, &block, snap.data_cache(), &[])
                .expect("committing");
            snap.try_commit().expect("commit");
            handlers.blockchain_committed_handler(None, &block);
            roots.push(handlers.current_root_hash().expect("root present"));
        }
        assert_eq!(history.next_height(), 8);
        drop(handlers);
        drop(history);

        // Reopen FlatHistoryStore read-only with NO RAM undo ring (simulating restart).
        let ro_history = FlatHistoryStore::open(&dir, cfg, true).expect("reopen ro");
        let read_cache = StoreCache::new(Arc::clone(&store));
        let tip_root = roots[7];

        // Height 0..=7 must all be provable strictly from PathTrie + FlatHistoryStore.
        for (h, &target_root) in roots.iter().enumerate() {
            let expected = (h as u32).to_le_bytes().to_vec();
            let fallback = FlatHistoryFallback {
                store: &ro_history,
                tip_height: 7,
                max_replay_blocks: DEFAULT_MAX_HISTORY_REPLAY_BLOCKS,
            };
            let proof = get_proof_with_history(
                &read_cache,
                target_root,
                &token_hash(),
                &balance_key(),
                Some(tip_root),
                None,
                Some(fallback),
            )
            .expect("historical proof");
            assert_eq!(verify_proof(target_root, &proof).expect("verify"), expected);
            assert_eq!(
                get_state_with_history(
                    &read_cache,
                    target_root,
                    &token_hash(),
                    &balance_key(),
                    Some(tip_root),
                    None,
                    Some(fallback),
                )
                .expect("historical state"),
                expected
            );
            // Without flat history, older committed roots fail closed with UnsupportedState (-606).
            if h < 7 {
                assert_eq!(
                    get_proof(&read_cache, target_root, &token_hash(), &balance_key()),
                    Err(StateProofError::UnsupportedState)
                );
            }
        }
        assert_eq!(
            get_proof(
                &read_cache,
                UInt256::from([0xee; 32]),
                &token_hash(),
                &balance_key()
            ),
            Err(StateProofError::UnknownStateRoot)
        );

        // Enforce max_replay_blocks DoS guard (distance 7 - 2 = 5 > 3).
        let capped = FlatHistoryFallback {
            store: &ro_history,
            tip_height: 7,
            max_replay_blocks: 3,
        };
        assert_eq!(
            get_state_with_history(
                &read_cache,
                roots[2],
                &token_hash(),
                &balance_key(),
                Some(tip_root),
                None,
                Some(capped),
            ),
            Err(StateProofError::UnsupportedState)
        );
        // Distance 7 - 4 = 3 <= 3 succeeds.
        assert_eq!(
            get_state_with_history(
                &read_cache,
                roots[4],
                &token_hash(),
                &balance_key(),
                Some(tip_root),
                None,
                Some(capped),
            )
            .expect("within cap"),
            4u32.to_le_bytes().to_vec()
        );
        // Zero 0xf0 hash-keyed trie nodes should exist anywhere on disk.
        assert!(
            read_cache
                .get(&StorageKey::from_slice(
                    crate::state_service::commit_handlers::STATE_ROOT_STORAGE_ID,
                    &[
                        crate::state_service::commit_handlers::PREFIX_TRIE_NODE,
                        0x00
                    ],
                ))
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
