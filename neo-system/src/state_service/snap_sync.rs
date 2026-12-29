//! Staged Sync plain-state MPT rebuild (Stage 4 -> Stage 5) and StateRoot-anchored
//! Snap Sync range proof verification.
//!
//! # Staged Sync (`rebuild_mpt_from_plain_state`)
//! After catching up millions of historical blocks in plain-state-only mode
//! (skipping per-block MPT updates), [`rebuild_mpt_from_plain_state`] streams
//! all live non-excluded contract storage entries from the store (excluding
//! `LedgerContract` `-4` and StateService `i32::MIN`), builds the canonical MPT
//! in a single O(N) bottom-up pass (archive `0xf0` hash-addressed or pruned
//! `0xf1` path-addressed), and atomically writes `StateRoot(tip_height)` plus
//! `PREFIX_LOCAL_ROOT_INDEX`.
//!
//! # Snap Sync (`StateRangeProof`)
//! A [`StateRangeProof`] carries a contiguous sorted slice of contract storage
//! entries `[origin, last_key]` (or `[origin, +∞)` when `is_complete_tail`)
//! plus the canonical MPT boundary nodes along the left (`origin`) and right
//! (`last_key`) lookup paths. [`verify_state_range_proof`] cryptographically
//! proves — with zero trust in the snapshot host — that:
//! - every supplied entry exists with the exact proven value,
//! - no entry inside `[origin, last_key]` (or past `last_key` on tail) was omitted,
//! - no forged entry was injected,
//! - and the reconstructed Merkle root equals the committee-signed `trusted_root`.

use crate::state_service::commit_handlers::{
    PREFIX_TRIE_NODE, STATE_ROOT_STORAGE_ID, StateServiceError, TrieNodeReader, TrieNodeStore,
    deserialize_state_root_record, serialize_state_root_record, state_root_record_key,
    state_root_record_raw_key,
};
use crate::state_service::state_root::{CURRENT_VERSION, StateRoot};
use crate::state_service::store::PREFIX_LOCAL_ROOT_INDEX;
use neo_cryptography::Crypto;
use neo_mpt::{
    BottomUpBuildStats, MAX_KEY_LENGTH, MAX_PROOF_KEY_BYTES, MAX_PROOF_NODE_BYTES, MAX_PROOF_NODES,
    MAX_VALUE_LENGTH, MptEncodedNodes, MptError, MptResult, MptStoreSnapshot, Node, NodeType,
    PATH_NODE_KEY_PREFIX, Trie, build_hash_trie_bottom_up, build_path_trie_bottom_up, node_key,
};
use neo_primitives::UInt256;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, Store, StoreCache};
use neo_storage::types::{StorageItem, StorageKey};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const LEDGER_CONTRACT_ID: i32 = -4;
const BRANCH_CHILDREN: usize = 17;
const BRANCH_VALUE_SLOT: usize = 16;

/// Maximum serialized boundary nodes accepted in a single [`StateRangeProof`].
///
/// A range proof traces at most two root-to-key paths (`origin` and `last_key`),
/// so an honest proof carries at most `2 * MAX_PROOF_NODES - 1` nodes.
pub const MAX_RANGE_PROOF_NODES: usize = MAX_PROOF_NODES * 2;

/// Maximum key/value entries accepted in a single [`StateRangeProof`] chunk.
pub const MAX_RANGE_PROOF_ENTRIES: usize = 65_536;

/// Computes the lexicographically smallest valid storage key (`len <= 68`)
/// strictly greater than `key`, or `None` when `key` is already the maximum
/// possible key (68 bytes of `0xff`) or exceeds [`MAX_PROOF_KEY_BYTES`].
#[must_use]
pub fn next_storage_key(key: &[u8]) -> Option<Vec<u8>> {
    if key.len() > MAX_PROOF_KEY_BYTES {
        return None;
    }
    if key.len() < MAX_PROOF_KEY_BYTES {
        let mut out = Vec::with_capacity(key.len() + 1);
        out.extend_from_slice(key);
        out.push(0);
        return Some(out);
    }
    let pos = key.iter().rposition(|&b| b < u8::MAX)?;
    let mut out = key[..=pos].to_vec();
    out[pos] += 1;
    Some(out)
}

struct SnapshotMptWriter<'a> {
    snapshot: &'a PersistenceDataCache,
    use_bulk_raw: bool,
}

impl MptStoreSnapshot for SnapshotMptWriter<'_> {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        let sk = TrieNodeStore::namespaced_key(key);
        Ok(self
            .snapshot
            .try_get_uncached(&sk)
            .map(StorageItem::into_bytes))
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        let sk = TrieNodeStore::namespaced_key(&key);
        let item = StorageItem::from_bytes(value);
        let res = if self.snapshot.try_get_uncached(&sk).is_some() {
            self.snapshot.try_update(sk, item)
        } else {
            self.snapshot.try_add(sk, item)
        };
        res.map_err(|e| MptError::storage(e.to_string()))
    }

    fn put_full_state_nodes_encoded(&self, prefix: u8, nodes: &MptEncodedNodes) -> MptResult<()> {
        if !self.use_bulk_raw {
            let mut batch = Vec::with_capacity(nodes.len());
            for (hash, value) in nodes.iter() {
                batch.push((
                    TrieNodeStore::namespaced_node_key(prefix, hash),
                    StorageItem::from_bytes(value.to_vec()),
                ));
            }
            return self
                .snapshot
                .try_update_batch_uncached(batch)
                .map_err(|e| MptError::storage(e.to_string()));
        }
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
            .map_err(|e| MptError::storage(e.to_string()))
    }

    fn put_path_nodes_encoded(&self, nodes: &neo_mpt::MptEncodedPathNodes) -> MptResult<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        if !self.use_bulk_raw {
            let mut batch = Vec::with_capacity(nodes.len());
            for (key, value) in nodes.iter() {
                batch.push((
                    TrieNodeStore::namespaced_key(key),
                    StorageItem::from_bytes(value.to_vec()),
                ));
            }
            return self
                .snapshot
                .try_update_batch_uncached(batch)
                .map_err(|e| MptError::storage(e.to_string()));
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
            .map_err(|e| MptError::storage(e.to_string()))
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        let sk = TrieNodeStore::namespaced_key(&key);
        if self.snapshot.try_get_uncached(&sk).is_some() {
            self.snapshot
                .try_delete(&sk)
                .map_err(|e| MptError::storage(e.to_string()))?;
        }
        Ok(())
    }
}

/// Rebuilds the pruned path-addressed MPT (`0xf1`) directly inside an open block
/// `snapshot` from its live contract storage (excluding `LedgerContract` and
/// `StateService` bookkeeping), removing any stale `0xf1` nodes first.
///
/// Used when a pruned node encounters a height gap (after restart or when a
/// subscriber attaches mid-catchup) so incremental diffs are never overlaid onto
/// a stale `PathTrie`.
pub(crate) fn rebuild_pruned_path_trie_in_snapshot(
    snapshot: &PersistenceDataCache,
) -> Result<UInt256, StateServiceError> {
    let entries = snapshot.scan_plain_contract_state();

    let path_prefix = StorageKey::from_prefix_and_suffix(
        STATE_ROOT_STORAGE_ID,
        PREFIX_TRIE_NODE,
        &[PATH_NODE_KEY_PREFIX],
    );
    let stale_path_keys: Vec<StorageKey> = snapshot
        .find(Some(&path_prefix), SeekDirection::Forward)
        .map(|(k, _)| k)
        .collect();
    for sk in stale_path_keys {
        snapshot
            .try_delete(&sk)
            .map_err(|e| StateServiceError::new(format!("delete stale path node: {e}")))?;
    }

    let empty_hash = Trie::<SnapshotMptWriter<'_>>::empty_root_hash();
    let writer = SnapshotMptWriter {
        snapshot,
        use_bulk_raw: false,
    };
    let stats = build_path_trie_bottom_up(&writer, &entries)
        .map_err(|e| StateServiceError::new(format!("bottom-up PathTrie rebuild failed: {e}")))?;
    Ok(stats.root_hash.unwrap_or(empty_hash))
}

/// Rebuilds the canonical MPT directly from the store's plain contract state
/// in a single bottom-up pass (Staged Sync Stage 4 -> Stage 5) and atomically
/// commits `StateRoot(tip_height)` and `PREFIX_LOCAL_ROOT_INDEX`.
///
/// Fails closed if `tip_height` already carries a conflicting `StateRoot` record
/// or if `PREFIX_LOCAL_ROOT_INDEX` is already ahead of `tip_height`.
pub fn rebuild_mpt_from_plain_state(
    store: &Arc<dyn Store>,
    tip_height: u32,
    full_state: bool,
) -> Result<(StateRoot, BottomUpBuildStats), StateServiceError> {
    let entries = {
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        cache.data_cache().scan_plain_contract_state()
    };
    rebuild_mpt_from_sorted_entries(store, tip_height, full_state, &entries)
}

/// Rebuilds the canonical MPT directly from an already-sorted slice of plain
/// contract state entries (e.g. freshly decoded from an `NCSP v2/v3` package),
/// skipping a redundant full-store scan of `State` right after bulk write.
pub fn rebuild_mpt_from_sorted_entries(
    store: &Arc<dyn Store>,
    tip_height: u32,
    full_state: bool,
    entries: &[(Vec<u8>, Vec<u8>)],
) -> Result<(StateRoot, BottomUpBuildStats), StateServiceError> {
    let mut cache = StoreCache::new_from_snapshot(store.snapshot());
    let snapshot = cache.data_cache();

    // Refuse regressing an already-committed local root cursor.
    let cursor_key = StorageKey::create(STATE_ROOT_STORAGE_ID, PREFIX_LOCAL_ROOT_INDEX);
    if let Some(existing_cursor) = snapshot.try_get_uncached(&cursor_key) {
        let raw: [u8; 8] = existing_cursor
            .value()
            .try_into()
            .map_err(|_| StateServiceError::new("malformed local state-root cursor"))?;
        let cur_height = u32::try_from(u64::from_be_bytes(raw))
            .map_err(|_| StateServiceError::new("local state-root cursor exceeds u32"))?;
        if cur_height > tip_height {
            return Err(StateServiceError::new(format!(
                "cannot rebuild MPT at height {tip_height}: local root cursor is already at {cur_height}"
            )));
        }
    }

    // In pruned path-based mode, remove any stale `0xf1` path-trie nodes first
    // so deleted keys (or an empty live state) never leave orphaned subtrees or
    // a stale `[0xf1]` root on disk.
    if !full_state {
        let path_prefix = StorageKey::from_prefix_and_suffix(
            STATE_ROOT_STORAGE_ID,
            PREFIX_TRIE_NODE,
            &[PATH_NODE_KEY_PREFIX],
        );
        let stale_path_keys: Vec<StorageKey> = snapshot
            .find(Some(&path_prefix), SeekDirection::Forward)
            .map(|(k, _)| k)
            .collect();
        for sk in stale_path_keys {
            snapshot
                .try_delete(&sk)
                .map_err(|e| StateServiceError::new(format!("delete stale path node: {e}")))?;
        }
    }

    let empty_hash = Trie::<SnapshotMptWriter<'_>>::empty_root_hash();
    let writer = SnapshotMptWriter {
        snapshot,
        use_bulk_raw: true,
    };
    let stats = if full_state {
        build_hash_trie_bottom_up(&writer, entries)
    } else {
        build_path_trie_bottom_up(&writer, entries)
    }
    .map_err(|e| StateServiceError::new(format!("bottom-up MPT rebuild failed: {e}")))?;

    let root_hash = stats.root_hash.unwrap_or(empty_hash);
    let state_root = StateRoot::new_current(tip_height, root_hash);

    let root_key = state_root_record_key(tip_height);
    if let Some(existing) = snapshot.try_get_uncached(&root_key) {
        let decoded =
            deserialize_state_root_record(tip_height, existing.value()).ok_or_else(|| {
                StateServiceError::new(format!("corrupt state root record at height {tip_height}"))
            })?;
        if decoded.version != CURRENT_VERSION || decoded.root_hash != root_hash {
            return Err(StateServiceError::new(format!(
                "rebuilt MPT root {root_hash} conflicts with existing state root {} at height {tip_height}",
                decoded.root_hash
            )));
        }
        if decoded.witness.is_none() {
            snapshot
                .try_update(
                    root_key,
                    StorageItem::from_bytes(serialize_state_root_record(&state_root)),
                )
                .map_err(|e| StateServiceError::new(format!("update state root: {e}")))?;
        }
    } else {
        let raw_key = state_root_record_raw_key(tip_height);
        let mut root_val = [0u8; 34];
        root_val[..32].copy_from_slice(root_hash.as_ref());
        root_val[32] = CURRENT_VERSION;
        root_val[33] = 0;
        snapshot
            .stage_bulk_raw_slice(&raw_key, &root_val)
            .map_err(|e| StateServiceError::new(format!("stage state root: {e}")))?;
    }

    let cursor_item = StorageItem::from_bytes(u64::from(tip_height).to_be_bytes().to_vec());
    if snapshot.try_get_uncached(&cursor_key).is_some() {
        snapshot
            .try_update(cursor_key, cursor_item)
            .map_err(|e| StateServiceError::new(format!("update local root cursor: {e}")))?;
    } else {
        snapshot
            .try_add(cursor_key, cursor_item)
            .map_err(|e| StateServiceError::new(format!("add local root cursor: {e}")))?;
    }

    cache
        .try_commit()
        .map_err(|e| StateServiceError::new(format!("commit rebuilt MPT failed: {e}")))?;

    Ok((state_root, stats))
}

/// Cryptographically verifiable contiguous range of contract storage entries
/// anchored to a committee-signed `StateRoot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateRangeProof {
    /// Inclusive lower bound storage key (`empty` means the very start of the trie).
    pub origin: Vec<u8>,
    /// Strictly ascending contiguous `(raw_storage_key, value)` pairs inside the range.
    pub entries: Vec<(Vec<u8>, Vec<u8>)>,
    /// Boundary MPT nodes serialized **without** reference count.
    pub proof_nodes: Vec<Vec<u8>>,
    /// `true` iff no entry exists in the trie strictly after the last returned key
    /// (or at/after `origin` when `entries` is empty).
    pub is_complete_tail: bool,
}

/// Generates a [`StateRangeProof`] covering up to `max_items` sorted keys `>= origin`
/// from an archive hash-addressed trie (`0xf0`) stored under `root_hash`.
pub fn build_state_range_proof(
    store_cache: &StoreCache,
    root_hash: UInt256,
    origin: &[u8],
    max_items: usize,
) -> Result<StateRangeProof, StateServiceError> {
    if max_items == 0 || max_items > MAX_RANGE_PROOF_ENTRIES {
        return Err(StateServiceError::new(format!(
            "range proof max_items {max_items} outside 1..={MAX_RANGE_PROOF_ENTRIES}"
        )));
    }
    if origin.len() > MAX_PROOF_KEY_BYTES {
        return Err(StateServiceError::new(
            "range proof origin exceeds max key length",
        ));
    }
    let reader = Arc::new(TrieNodeReader::new(store_cache));
    let empty_hash = Trie::<TrieNodeReader<'_>>::empty_root_hash();
    if root_hash == empty_hash {
        return Ok(StateRangeProof {
            origin: origin.to_vec(),
            entries: Vec::new(),
            proof_nodes: Vec::new(),
            is_complete_tail: true,
        });
    }
    if reader
        .try_get(&node_key(&root_hash))
        .map_err(|e| StateServiceError::new(e.to_string()))?
        .is_none()
    {
        return Err(StateServiceError::new(format!(
            "state root {root_hash} not found in archive trie"
        )));
    }

    let mut trie = Trie::new(Arc::clone(&reader), Some(root_hash), true);
    let mut entries = Vec::new();
    let is_complete_tail = if !origin.is_empty()
        && let Some(exact_val) = trie
            .get(origin)
            .map_err(|e| StateServiceError::new(format!("range exact lookup failed: {e}")))?
    {
        // `Trie::find_limited` excludes `from` (`path != from`); probe exact `origin`
        // first so the returned range satisfies inclusive `>= origin` semantics.
        entries.push((origin.to_vec(), exact_val));
        let rest_need = max_items; // (max_items - 1) returned + 1 lookahead
        let rest = trie
            .find_limited(&[], Some(origin), Some(rest_need))
            .map_err(|e| StateServiceError::new(format!("range scan failed: {e}")))?;
        let tail = rest.len() < rest_need;
        for entry in rest.into_iter().take(max_items - 1) {
            entries.push((entry.key, entry.value));
        }
        tail
    } else {
        let from = (!origin.is_empty()).then_some(origin);
        // Request `max_items + 1` strictly after `origin` to determine exact tail status.
        let found = trie
            .find_limited(&[], from, Some(max_items.saturating_add(1)))
            .map_err(|e| StateServiceError::new(format!("range scan failed: {e}")))?;
        let tail = found.len() <= max_items;
        entries.reserve(found.len().min(max_items));
        for entry in found.into_iter().take(max_items) {
            entries.push((entry.key, entry.value));
        }
        tail
    };

    // Collect deduplicated boundary nodes along `origin` and `last_key` (if any).
    let mut node_set: HashSet<Vec<u8>> = HashSet::new();
    let origin_nibbles = to_nibbles(origin);
    collect_boundary_nodes(reader.as_ref(), root_hash, &origin_nibbles, &mut node_set)?;
    if let Some((last_key, _)) = entries.last() {
        let last_nibbles = to_nibbles(last_key);
        collect_boundary_nodes(reader.as_ref(), root_hash, &last_nibbles, &mut node_set)?;
    }

    let mut proof_nodes: Vec<Vec<u8>> = node_set.into_iter().collect();
    proof_nodes.sort();
    Ok(StateRangeProof {
        origin: origin.to_vec(),
        entries,
        proof_nodes,
        is_complete_tail,
    })
}

fn collect_boundary_nodes(
    reader: &TrieNodeReader<'_>,
    root_hash: UInt256,
    target_nibbles: &[u8],
    out: &mut HashSet<Vec<u8>>,
) -> Result<(), StateServiceError> {
    let mut cur_hash = root_hash;
    let mut rem = target_nibbles;
    for _step in 0..MAX_PROOF_NODES {
        let bytes = reader
            .try_get(&node_key(&cur_hash))
            .map_err(|e| StateServiceError::new(e.to_string()))?
            .ok_or_else(|| StateServiceError::new(format!("missing trie node {cur_hash}")))?;
        let mut r = MemoryReader::new(&bytes);
        let node = Node::deserialize(&mut r)
            .map_err(|e| StateServiceError::new(format!("decode trie node: {e}")))?;
        if r.position() != bytes.len() {
            return Err(StateServiceError::new(
                "trailing bytes in persisted trie node",
            ));
        }
        let without_ref = node
            .to_array_without_reference()
            .map_err(|e| StateServiceError::new(e.to_string()))?;
        out.insert(without_ref);

        match node.node_type {
            NodeType::LeafNode | NodeType::Empty | NodeType::HashNode => return Ok(()),
            NodeType::ExtensionNode => {
                if !rem.starts_with(node.key()) {
                    return Ok(());
                }
                rem = &rem[node.key().len()..];
                match node.next() {
                    Some(next) if next.node_type == NodeType::HashNode => cur_hash = next.hash(),
                    _ => return Ok(()),
                }
            }
            NodeType::BranchNode => {
                let slot = if rem.is_empty() {
                    BRANCH_VALUE_SLOT
                } else {
                    let s = rem[0] as usize;
                    rem = &rem[1..];
                    s
                };
                match node.child(slot) {
                    Some(child) if child.node_type == NodeType::HashNode => {
                        cur_hash = child.hash();
                    }
                    _ => return Ok(()),
                }
            }
        }
    }
    Err(StateServiceError::new(
        "trie traversal exceeded MAX_PROOF_NODES while collecting boundary nodes",
    ))
}

/// Verifies `range` cryptographically against `trusted_root`.
///
/// Guarantees zero forged entries, zero altered values, and zero omitted
/// interior keys anywhere inside `[origin, last_key]` (or `[origin, +∞)` when
/// `is_complete_tail == true`).
pub fn verify_state_range_proof(
    trusted_root: UInt256,
    range: &StateRangeProof,
) -> Result<(), StateServiceError> {
    if range.origin.len() > MAX_PROOF_KEY_BYTES {
        return Err(StateServiceError::new(
            "range proof origin exceeds max key length",
        ));
    }

    let empty_hash = Trie::<TrieNodeReader<'_>>::empty_root_hash();
    if trusted_root == empty_hash {
        if range.entries.is_empty() && range.proof_nodes.is_empty() && range.is_complete_tail {
            return Ok(());
        }
        return Err(StateServiceError::new(
            "non-empty, malformed, or incomplete range proof against empty state root",
        ));
    }

    if range.entries.is_empty() && !range.is_complete_tail {
        return Err(StateServiceError::new(
            "range proof for non-empty state root cannot be empty unless is_complete_tail is true",
        ));
    }
    if range.entries.len() > MAX_RANGE_PROOF_ENTRIES {
        return Err(StateServiceError::new(format!(
            "range proof entry count {} exceeds limit {MAX_RANGE_PROOF_ENTRIES}",
            range.entries.len()
        )));
    }
    if range.proof_nodes.len() > MAX_RANGE_PROOF_NODES {
        return Err(StateServiceError::new(format!(
            "range proof node count {} exceeds limit {MAX_RANGE_PROOF_NODES}",
            range.proof_nodes.len()
        )));
    }

    // Validate strict ascending order, key bounds, and value bounds.
    let mut nibble_entries: Vec<(Vec<u8>, &[u8])> = Vec::with_capacity(range.entries.len());
    for (idx, (k, v)) in range.entries.iter().enumerate() {
        if k.is_empty() || k.len() > MAX_PROOF_KEY_BYTES {
            return Err(StateServiceError::new(
                "range proof key outside valid bounds",
            ));
        }
        if v.len() > MAX_VALUE_LENGTH {
            return Err(StateServiceError::new(
                "range proof value exceeds MAX_VALUE_LENGTH",
            ));
        }
        if k.as_slice() < range.origin.as_slice() {
            return Err(StateServiceError::new(
                "range proof entry precedes requested origin",
            ));
        }
        if idx > 0 && range.entries[idx - 1].0 >= *k {
            return Err(StateServiceError::new(
                "range proof entries are not strictly ascending",
            ));
        }
        nibble_entries.push((to_nibbles(k), v.as_slice()));
    }

    // Decode proof nodes and index strictly by their SHA-256d hash.
    let mut proof_map: HashMap<UInt256, Node> = HashMap::with_capacity(range.proof_nodes.len());
    for raw in &range.proof_nodes {
        if raw.is_empty() || raw.len() > MAX_PROOF_NODE_BYTES {
            return Err(StateServiceError::new(
                "range proof node size outside bounds",
            ));
        }
        let hash = UInt256::from(Crypto::hash256(raw));
        let mut with_ref = Vec::with_capacity(raw.len() + 1);
        with_ref.extend_from_slice(raw);
        with_ref.push(1u8);
        let mut r = MemoryReader::new(&with_ref);
        let node = Node::deserialize(&mut r)
            .map_err(|e| StateServiceError::new(format!("malformed range proof node: {e}")))?;
        if r.position() != with_ref.len()
            || matches!(node.node_type, NodeType::HashNode | NodeType::Empty)
        {
            return Err(StateServiceError::new(
                "invalid node type or trailing bytes in range proof",
            ));
        }
        if proof_map.insert(hash, node).is_some() {
            return Err(StateServiceError::new(
                "duplicate node carried in range proof",
            ));
        }
    }

    let origin_nibbles = to_nibbles(&range.origin);
    let last_nibbles = nibble_entries.last().map(|(k, _)| k.clone());
    let mut cursor = 0usize;

    let mut cur_path = Vec::with_capacity(MAX_PROOF_KEY_BYTES * 2);
    let computed = verify_node(
        trusted_root,
        &proof_map,
        &nibble_entries,
        &mut cursor,
        &mut cur_path,
        &origin_nibbles,
        last_nibbles.as_deref(),
        range.is_complete_tail,
        true,
        true,
    )?;

    if computed != Some(trusted_root) {
        return Err(StateServiceError::new(
            "range proof root hash does not match trusted state root",
        ));
    }
    if cursor != nibble_entries.len() {
        return Err(StateServiceError::new(
            "range proof carried unconsumed extra entries",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn verify_node(
    expected_hash: UInt256,
    proof_map: &HashMap<UInt256, Node>,
    entries: &[(Vec<u8>, &[u8])],
    cursor: &mut usize,
    cur_path: &mut Vec<u8>,
    origin: &[u8],
    last_key: Option<&[u8]>,
    is_complete_tail: bool,
    on_left_edge: bool,
    on_right_edge: bool,
) -> Result<Option<UInt256>, StateServiceError> {
    // Strictly interior subtrees must be reconstructed solely from supplied entries
    // — NEVER from proof_map — so no interior key can be omitted or substituted.
    if !on_left_edge && !on_right_edge {
        let end = find_subtree_end(entries, *cursor, cur_path);
        let sub_hash = build_subtree_hash(&entries[*cursor..end], cur_path.len());
        *cursor = end;
        return if sub_hash == Some(expected_hash) {
            Ok(Some(expected_hash))
        } else {
            Err(StateServiceError::new(
                "interior range entries do not match committed subtree hash",
            ))
        };
    }

    let node = proof_map.get(&expected_hash).ok_or_else(|| {
        StateServiceError::new(format!("range proof missing boundary node {expected_hash}"))
    })?;

    match node.node_type {
        NodeType::LeafNode => {
            let in_left = cur_path.as_slice() >= origin;
            let in_right = match last_key {
                Some(lk) => cur_path.as_slice() <= lk,
                None => false,
            };
            if !in_left {
                return Ok(Some(expected_hash));
            }
            if !in_right {
                if is_complete_tail {
                    return Err(StateServiceError::new(
                        "range proof claimed complete tail but leaf exists past end",
                    ));
                }
                return Ok(Some(expected_hash));
            }
            let Some((entry_key, entry_val)) = entries.get(*cursor) else {
                return Err(StateServiceError::new(
                    "range proof omitted a leaf inside the proven range",
                ));
            };
            if entry_key.as_slice() != cur_path.as_slice() || *entry_val != node.value() {
                return Err(StateServiceError::new(
                    "range proof leaf mismatch (forged, omitted, or altered entry)",
                ));
            }
            *cursor += 1;
            Ok(Some(expected_hash))
        }
        NodeType::ExtensionNode => {
            let ext_key = node.key();
            if cur_path.len().saturating_add(ext_key.len()) > MAX_KEY_LENGTH {
                return Err(StateServiceError::new(
                    "range proof extension path exceeds MAX_KEY_LENGTH",
                ));
            }
            let prev_len = cur_path.len();
            cur_path.extend_from_slice(ext_key);

            let child_hash = match node.next() {
                Some(n) if n.node_type == NodeType::HashNode => n.hash(),
                _ => {
                    cur_path.truncate(prev_len);
                    return Err(StateServiceError::new(
                        "invalid extension child in range proof",
                    ));
                }
            };

            let (next_left, skip_left) = if on_left_edge {
                match cmp_prefix_against_key(cur_path, origin) {
                    Ordering::Less => (false, true),
                    Ordering::Equal => (true, false),
                    Ordering::Greater => (false, false),
                }
            } else {
                (false, false)
            };
            if skip_left {
                cur_path.truncate(prev_len);
                return Ok(Some(expected_hash));
            }

            let (next_right, skip_right) = if on_right_edge {
                match last_key {
                    None => {
                        if is_complete_tail {
                            if !next_left {
                                cur_path.truncate(prev_len);
                                return Err(StateServiceError::new(
                                    "range proof claimed complete empty tail but extension exists > origin",
                                ));
                            }
                            // `origin` shares this prefix; descend with both edges active so
                            // leaves `< origin` pass while any leaf/subtree `>= origin` fails.
                            (true, false)
                        } else {
                            (false, true)
                        }
                    }
                    Some(lk) => match cmp_prefix_against_key(cur_path, lk) {
                        Ordering::Greater => (false, true),
                        Ordering::Equal => (true, false),
                        Ordering::Less => (false, false),
                    },
                }
            } else {
                (false, false)
            };
            if skip_right {
                if is_complete_tail {
                    cur_path.truncate(prev_len);
                    return Err(StateServiceError::new(
                        "range proof claimed complete tail but extension exists past last key",
                    ));
                }
                cur_path.truncate(prev_len);
                return Ok(Some(expected_hash));
            }

            let verified_child = verify_node(
                child_hash,
                proof_map,
                entries,
                cursor,
                cur_path,
                origin,
                last_key,
                is_complete_tail,
                next_left,
                next_right,
            )?;
            cur_path.truncate(prev_len);
            if verified_child != Some(child_hash) {
                return Err(StateServiceError::new("extension child hash mismatch"));
            }
            Ok(Some(expected_hash))
        }
        NodeType::BranchNode => {
            // 1) Slot 16: value leaf located at exact `cur_path`.
            if let Some(slot_val) = node.child(BRANCH_VALUE_SLOT) {
                let leaf_hash = slot_val.hash();
                let in_left = !on_left_edge || cur_path.as_slice() >= origin;
                let in_right = if !on_right_edge {
                    true
                } else {
                    match last_key {
                        Some(lk) => cur_path.as_slice() <= lk,
                        None => false,
                    }
                };
                if in_left && in_right {
                    let Some((entry_key, entry_val)) = entries.get(*cursor) else {
                        return Err(StateServiceError::new(
                            "range proof omitted branch value leaf",
                        ));
                    };
                    if entry_key.as_slice() != cur_path.as_slice() {
                        return Err(StateServiceError::new(
                            "range proof branch value leaf missing or out of order",
                        ));
                    }
                    let computed_leaf = hash_leaf_value(entry_val);
                    if computed_leaf != leaf_hash {
                        return Err(StateServiceError::new(
                            "range proof branch value leaf hash mismatch",
                        ));
                    }
                    *cursor += 1;
                } else if in_left && is_complete_tail {
                    return Err(StateServiceError::new(
                        "range proof claimed complete tail but branch value exists past end",
                    ));
                }
            }

            // 2) Slots 0..=15.
            for slot in 0u8..16 {
                let Some(child) = node.child(slot as usize) else {
                    continue;
                };
                let child_hash = child.hash();
                if cur_path.len() >= MAX_KEY_LENGTH {
                    return Err(StateServiceError::new(
                        "range proof branch path exceeds MAX_KEY_LENGTH",
                    ));
                }
                cur_path.push(slot);

                let (next_left, skip_left) = if on_left_edge {
                    match cmp_prefix_against_key(cur_path, origin) {
                        Ordering::Less => (false, true),
                        Ordering::Equal => (true, false),
                        Ordering::Greater => (false, false),
                    }
                } else {
                    (false, false)
                };
                if skip_left {
                    cur_path.pop();
                    continue;
                }

                let (next_right, skip_right) = if on_right_edge {
                    match last_key {
                        None => {
                            if is_complete_tail {
                                if !next_left {
                                    cur_path.pop();
                                    return Err(StateServiceError::new(
                                        "range proof claimed complete empty tail but branch child exists > origin",
                                    ));
                                }
                                (true, false)
                            } else {
                                (false, true)
                            }
                        }
                        Some(lk) => match cmp_prefix_against_key(cur_path, lk) {
                            Ordering::Greater => (false, true),
                            Ordering::Equal => (true, false),
                            Ordering::Less => (false, false),
                        },
                    }
                } else {
                    (false, false)
                };
                if skip_right {
                    if is_complete_tail {
                        cur_path.pop();
                        return Err(StateServiceError::new(
                            "range proof claimed complete tail but branch child exists past last key",
                        ));
                    }
                    cur_path.pop();
                    continue;
                }

                let verified = verify_node(
                    child_hash,
                    proof_map,
                    entries,
                    cursor,
                    cur_path,
                    origin,
                    last_key,
                    is_complete_tail,
                    next_left,
                    next_right,
                )?;
                cur_path.pop();
                if verified != Some(child_hash) {
                    return Err(StateServiceError::new("branch child hash mismatch"));
                }
            }

            Ok(Some(expected_hash))
        }
        NodeType::Empty | NodeType::HashNode => Err(StateServiceError::new(
            "unexpected empty or hash node in range proof",
        )),
    }
}

/// Compares a trie node's nibble `prefix` against a target nibble `key`.
///
/// Returns `Less` if every key under `prefix` is strictly `< key`,
/// `Greater` if every key under `prefix` is strictly `> key`, or
/// `Equal` if `prefix` overlaps (is a prefix of) `key` (meaning `key` passes inside).
#[inline]
fn cmp_prefix_against_key(prefix: &[u8], key: &[u8]) -> Ordering {
    let common = prefix.len().min(key.len());
    match prefix[..common].cmp(&key[..common]) {
        Ordering::Less => Ordering::Less,
        Ordering::Greater => Ordering::Greater,
        Ordering::Equal => {
            if prefix.len() > key.len() {
                // Every key starting with `prefix` is strictly longer than `key`, hence `> key`.
                Ordering::Greater
            } else {
                // `prefix` is a prefix of `key` (or equal): subtree overlaps `key`.
                Ordering::Equal
            }
        }
    }
}

#[inline]
fn find_subtree_end(entries: &[(Vec<u8>, &[u8])], start: usize, prefix: &[u8]) -> usize {
    let mut i = start;
    while i < entries.len() && entries[i].0.starts_with(prefix) {
        i += 1;
    }
    i
}

fn build_subtree_hash(items: &[(Vec<u8>, &[u8])], depth: usize) -> Option<UInt256> {
    if items.is_empty() {
        return None;
    }
    if items.len() == 1 {
        let (key, val) = &items[0];
        let leaf_hash = hash_leaf_value(val);
        let rem = &key[depth..];
        if rem.is_empty() {
            return Some(leaf_hash);
        }
        return Some(hash_extension(rem, leaf_hash));
    }
    let first = &items[0].0[depth..];
    let last = &items[items.len() - 1].0[depth..];
    let mut lcp = 0usize;
    let lim = first.len().min(last.len());
    while lcp < lim && first[lcp] == last[lcp] {
        lcp += 1;
    }
    if lcp > 0 {
        let child = build_subtree_hash(items, depth + lcp)?;
        return Some(hash_extension(&first[..lcp], child));
    }
    let mut child_hashes: [Option<UInt256>; BRANCH_CHILDREN] = [None; BRANCH_CHILDREN];
    let mut cursor = 0usize;
    if items[0].0.len() == depth {
        child_hashes[BRANCH_VALUE_SLOT] = Some(hash_leaf_value(items[0].1));
        cursor = 1;
    }
    for nibble in 0u8..16 {
        let start = cursor;
        while cursor < items.len() && items[cursor].0[depth] == nibble {
            cursor += 1;
        }
        if cursor > start {
            child_hashes[nibble as usize] = build_subtree_hash(&items[start..cursor], depth + 1);
        }
    }
    Some(hash_branch(&child_hashes))
}

#[inline]
fn to_nibbles(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() * 2);
    for &b in raw {
        out.push(b >> 4);
        out.push(b & 0x0f);
    }
    out
}

#[inline]
fn hash_leaf_value(value: &[u8]) -> UInt256 {
    let mut buf = Vec::with_capacity(1 + 5 + value.len());
    buf.push(NodeType::LeafNode.to_byte());
    neo_primitives::codec::var_int::write_var_int(value.len() as u64, &mut buf);
    buf.extend_from_slice(value);
    UInt256::from(Crypto::hash256(&buf))
}

#[inline]
fn hash_extension(key_slice: &[u8], child: UInt256) -> UInt256 {
    let mut buf = Vec::with_capacity(1 + 5 + key_slice.len() + 33);
    buf.push(NodeType::ExtensionNode.to_byte());
    neo_primitives::codec::var_int::write_var_int(key_slice.len() as u64, &mut buf);
    buf.extend_from_slice(key_slice);
    buf.push(NodeType::HashNode.to_byte());
    buf.extend_from_slice(child.as_ref());
    UInt256::from(Crypto::hash256(&buf))
}

#[inline]
fn hash_branch(children: &[Option<UInt256>; BRANCH_CHILDREN]) -> UInt256 {
    let mut buf = Vec::with_capacity(1 + BRANCH_CHILDREN * 33);
    buf.push(NodeType::BranchNode.to_byte());
    for slot in children {
        if let Some(h) = slot {
            buf.push(NodeType::HashNode.to_byte());
            buf.extend_from_slice(h.as_ref());
        } else {
            buf.push(NodeType::Empty.to_byte());
        }
    }
    UInt256::from(Crypto::hash256(&buf))
}

/// Verifies a single Snap Sync range chunk against `trusted_root` and
/// `expected_origin`, rejects reserved storage namespaces (`k.len() < 4`,
/// `LedgerContract` `-4`, StateService `i32::MIN`), removes any stale
/// non-reserved keys inside `[expected_origin, last_key]` (or
/// `[expected_origin, +∞)` when `is_complete_tail == true`), and atomically
/// commits the proven entries.
///
/// Returns the next inclusive cursor (`None` when `is_complete_tail == true` or
/// when `last_key` is already the maximum 68-byte all-`0xff` key).
pub fn verify_and_apply_snap_range(
    store: &Arc<dyn Store>,
    trusted_root: UInt256,
    expected_origin: &[u8],
    range: &StateRangeProof,
) -> Result<Option<Vec<u8>>, StateServiceError> {
    if range.origin.as_slice() != expected_origin {
        return Err(StateServiceError::new(
            "range proof origin does not match requested cursor",
        ));
    }
    verify_state_range_proof(trusted_root, range)?;
    for (k, _) in &range.entries {
        if k.len() < 4 {
            return Err(StateServiceError::new(
                "range proof entry key shorter than 4-byte contract id",
            ));
        }
        let cid = i32::from_le_bytes([k[0], k[1], k[2], k[3]]);
        if cid == LEDGER_CONTRACT_ID || cid == STATE_ROOT_STORAGE_ID {
            return Err(StateServiceError::new(format!(
                "range proof entry targets reserved contract id {cid}"
            )));
        }
    }

    let snap = store.snapshot();
    let mut cache = StoreCache::new_from_snapshot(Arc::clone(&snap));
    // Remove stale non-reserved contract keys inside the proven interval before upserting.
    // Use paginated `seek_limited_bytes` so non-empty stores skip keys before `expected_origin`
    // and stop immediately past `upper_bound` instead of scanning the entire keyspace.
    let upper_bound = (!range.is_complete_tail)
        .then(|| range.entries.last().map(|(k, _)| k.as_slice()))
        .flatten();
    let is_stale = |raw: &[u8]| -> bool {
        if raw.len() >= 4 {
            let cid = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
            if cid == LEDGER_CONTRACT_ID || cid == STATE_ROOT_STORAGE_ID {
                return false;
            }
        }
        range
            .entries
            .binary_search_by(|(ek, _)| ek.as_slice().cmp(raw))
            .is_err()
    };
    let mut stale_keys: Vec<StorageKey> = Vec::new();
    let mut cursor: Option<Vec<u8>> = if expected_origin.is_empty() {
        None
    } else {
        if snap.try_get_bytes(expected_origin).is_some()
            && upper_bound.is_none_or(|upper| expected_origin <= upper)
            && is_stale(expected_origin)
        {
            stale_keys.push(StorageKey::from_bytes(expected_origin));
        }
        Some(expected_origin.to_vec())
    };
    const STALE_SCAN_BATCH: usize = 512;
    'scan: loop {
        let batch = snap.seek_limited_bytes(
            None,
            cursor.as_deref(),
            SeekDirection::Forward,
            STALE_SCAN_BATCH,
        );
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        let mut last_key = None;
        for (raw, _) in batch {
            if let Some(upper) = upper_bound
                && raw.as_slice() > upper
            {
                break 'scan;
            }
            if is_stale(&raw) {
                stale_keys.push(StorageKey::from_bytes(&raw));
            }
            last_key = Some(raw);
        }
        if batch_len < STALE_SCAN_BATCH {
            break;
        }
        cursor = last_key;
    }
    for sk in stale_keys {
        cache
            .try_delete(sk)
            .map_err(|e| StateServiceError::new(e.to_string()))?;
    }

    for (k, v) in &range.entries {
        let sk = StorageKey::from_bytes(k);
        let item = StorageItem::from_bytes(v.clone());
        if cache.data_cache().try_get_uncached(&sk).is_some() {
            cache
                .try_update(sk, item)
                .map_err(|e| StateServiceError::new(e.to_string()))?;
        } else {
            cache
                .try_add(sk, item)
                .map_err(|e| StateServiceError::new(e.to_string()))?;
        }
    }
    cache
        .try_commit()
        .map_err(|e| StateServiceError::new(format!("commit snap chunk failed: {e}")))?;

    if range.is_complete_tail {
        return Ok(None);
    }
    let last = &range.entries.last().expect("non-tail checked non-empty").0;
    Ok(next_storage_key(last))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_service::commit_handlers::StateServiceCommitHandlers;
    use neo_storage::persistence::providers::MemoryStore;

    fn seed_plain_store(count: usize) -> Arc<dyn Store> {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut sc = StoreCache::new_from_snapshot(store.snapshot());
        // Include LedgerContract (-4) entry to verify rebuild excludes it identically to CommitHandlers.
        sc.try_add(
            StorageKey::new(-4, vec![0x01, 0x02]),
            StorageItem::from_bytes(vec![0xFF; 8]),
        )
        .expect("ledger");
        for i in 0..count {
            let cid = if i % 3 == 0 { -6 } else { 7 + (i % 4) as i32 };
            let mut key = vec![20u8];
            key.extend_from_slice(&(i as u32).to_be_bytes());
            sc.try_add(
                StorageKey::new(cid, key),
                StorageItem::from_bytes(format!("value-{i}").into_bytes()),
            )
            .expect("add");
        }
        // Prefix collision key (slot-16 branch leaf!).
        sc.try_add(
            StorageKey::new(7, vec![20u8, 0, 0, 0, 0, 0xAA]),
            StorageItem::from_bytes(b"prefix-child".to_vec()),
        )
        .expect("prefix child");
        sc.try_commit().expect("commit");
        store
    }

    #[test]
    fn staged_sync_rebuild_matches_incremental_state_service_for_archive_and_pruned() {
        for full_state in [true, false] {
            let inc_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
            let inc_cache = Arc::new(StoreCache::new(Arc::clone(&inc_store)));
            let inc_handlers =
                StateServiceCommitHandlers::new_with_full_state(inc_cache, true, full_state)
                    .expect("handlers");

            // Incremental commit of plain state on reference store.
            let mut inc_sc = StoreCache::new_from_snapshot(inc_store.snapshot());
            let seeded = seed_plain_store(120);
            for (k, v) in seeded.find(None, SeekDirection::Forward) {
                inc_sc.try_add(k, v).expect("seed inc");
            }
            inc_handlers
                .commit_block(42, inc_sc.data_cache())
                .expect("inc commit_block");
            inc_sc.try_commit().expect("inc commit");
            let expected_root = inc_handlers.get_state_root(42).expect("inc root").root_hash;

            // Staged Sync Stage 5 bottom-up rebuild straight from plain state.
            let (rebuilt_root, stats) =
                rebuild_mpt_from_plain_state(&seeded, 42, full_state).expect("rebuild");
            assert_eq!(rebuilt_root.index, 42);
            assert_eq!(rebuilt_root.root_hash, expected_root);
            assert_eq!(stats.leaf_count, 121);
            assert!(stats.nodes_written > 0);

            // Reopening `StateServiceCommitHandlers` on the rebuilt DB must recover cleanly!
            let reopen_cache = Arc::new(StoreCache::new(Arc::clone(&seeded)));
            let reopened =
                StateServiceCommitHandlers::new_with_full_state(reopen_cache, true, full_state)
                    .expect("reopen");
            assert_eq!(reopened.recover_from_storage().expect("recover"), Some(42));
            assert_eq!(reopened.current_root_hash(), Some(expected_root));
        }
    }

    #[test]
    fn catchup_defer_mpt_skips_intermediate_writes_and_rebuilds_exact_root() {
        // Archive mode (`full_state = true`) must never defer per-block MPT updates.
        let arch_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let arch_handlers = StateServiceCommitHandlers::new_with_full_state(
            Arc::new(StoreCache::new(Arc::clone(&arch_store))),
            true,
            true,
        )
        .expect("arch handlers");
        assert!(!arch_handlers.can_defer_mpt_for_catchup());
        assert!(!arch_handlers.set_catchup_defer_mpt(true));

        // Pruned mode (`full_state = false`) defers during catch-up and rebuilds exact tip root.
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cache = Arc::new(StoreCache::new(Arc::clone(&store)));
        let handlers = StateServiceCommitHandlers::new_with_full_state(cache, true, false)
            .expect("pruned handlers");
        assert!(handlers.can_defer_mpt_for_catchup());
        assert!(handlers.set_catchup_defer_mpt(true));
        assert!(handlers.is_catchup_mpt_deferred());

        let seeded = seed_plain_store(64);
        let mut sc = StoreCache::new_from_snapshot(store.snapshot());
        for (k, v) in seeded.find(None, SeekDirection::Forward) {
            sc.try_add(k, v).expect("seed");
        }
        let mut dummy_block = neo_protocol::payloads::Block::new();
        dummy_block.header.set_index(10);
        handlers
            .try_blockchain_committing_handler(None, &dummy_block, sc.data_cache(), &[])
            .expect("deferred commit");
        sc.try_commit().expect("commit plain state");
        handlers.blockchain_committed_handler(None, &dummy_block);

        assert!(handlers.needs_mpt_rebuild());
        assert!(handlers.get_state_root(10).is_none());
        assert!(handlers.current_root_hash().is_none());

        let rebuilt = handlers
            .rebuild_deferred_mpt_at_tip(&store, None, 10)
            .expect("rebuild")
            .expect("some root");
        let (expected, _) = rebuild_mpt_from_plain_state(&seeded, 10, false).expect("expected");
        assert_eq!(rebuilt.root_hash, expected.root_hash);
        assert_eq!(handlers.current_root_hash(), Some(expected.root_hash));
        assert_eq!(handlers.current_root_index(), Some(10));
        assert!(!handlers.needs_mpt_rebuild());
        assert!(!handlers.is_catchup_mpt_deferred());
    }

    #[test]
    fn pruned_commit_rebuilds_exact_root_across_restart_gap_instead_of_corrupting() {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cache = Arc::new(StoreCache::new(Arc::clone(&store)));
        let handlers =
            StateServiceCommitHandlers::new_with_full_state(cache, true, false).expect("handlers");

        // Commit block 1 normally (disk cursor = 1).
        let mut sc1 = StoreCache::new_from_snapshot(store.snapshot());
        sc1.try_add(
            StorageKey::new(42, vec![0x01]),
            StorageItem::from_bytes(vec![0xAA]),
        )
        .expect("add b1");
        let mut b1 = neo_protocol::payloads::Block::new();
        b1.header.set_index(1);
        handlers
            .try_blockchain_committing_handler(None, &b1, sc1.data_cache(), &[])
            .expect("commit b1");
        sc1.try_commit().expect("store b1");
        handlers.blockchain_committed_handler(None, &b1);

        // Simulate blocks 2..=9 persisted while deferred, then crash & restart (flags lost!).
        let mut sc_gap = StoreCache::new_from_snapshot(store.snapshot());
        sc_gap
            .try_add(
                StorageKey::new(42, vec![0x02]),
                StorageItem::from_bytes(vec![0xBB]),
            )
            .expect("add gap");
        sc_gap.try_commit().expect("store gap");
        let reopened = StateServiceCommitHandlers::new_with_full_state(
            Arc::new(StoreCache::new(Arc::clone(&store))),
            true,
            false,
        )
        .expect("reopened");
        assert_eq!(reopened.recover_from_storage().expect("recover"), Some(1));

        // Next block is 10 (height gap 1 -> 10). Batch session MUST refuse to overlay onto
        // stale block-1 PathTrie; single-block commit must rebuild atomically from snapshot.
        let mut sc10 = StoreCache::new_from_snapshot(store.snapshot());
        sc10.try_add(
            StorageKey::new(42, vec![0x03]),
            StorageItem::from_bytes(vec![0xCC]),
        )
        .expect("add b10");
        assert!(
            reopened
                .try_begin_batch_session(sc10.data_cache(), None, 10)
                .is_none(),
            "batch session must refuse pruned height gap across restart"
        );
        let mut b10 = neo_protocol::payloads::Block::new();
        b10.header.set_index(10);
        reopened
            .try_blockchain_committing_handler(None, &b10, sc10.data_cache(), &[])
            .expect("commit b10");
        sc10.try_commit().expect("store b10");
        reopened.blockchain_committed_handler(None, &b10);

        let (expected10, _) = rebuild_mpt_from_plain_state(&store, 10, false).expect("expected10");
        assert_eq!(reopened.current_root_hash(), Some(expected10.root_hash));
        assert_eq!(reopened.current_root_index(), Some(10));

        // Block 11 (empty) must carry forward the exact rebuilt root.
        let mut sc11 = StoreCache::new_from_snapshot(store.snapshot());
        let mut b11 = neo_protocol::payloads::Block::new();
        b11.header.set_index(11);
        reopened
            .try_blockchain_committing_handler(None, &b11, sc11.data_cache(), &[])
            .expect("commit b11");
        sc11.try_commit().expect("store b11");
        reopened.blockchain_committed_handler(None, &b11);
        assert_eq!(reopened.current_root_hash(), Some(expected10.root_hash));
        assert_eq!(reopened.current_root_index(), Some(11));

        // Block 12 (add, update, delete) must advance cleanly atop the rebuilt PathTrie.
        let mut sc12 = StoreCache::new_from_snapshot(store.snapshot());
        sc12.try_add(
            StorageKey::new(42, vec![0x04]),
            StorageItem::from_bytes(vec![0xDD]),
        )
        .expect("add b12");
        sc12.try_update(
            StorageKey::new(42, vec![0x01]),
            StorageItem::from_bytes(vec![0xEE]),
        )
        .expect("upd b12");
        sc12.try_delete(StorageKey::new(42, vec![0x02]))
            .expect("del b12");
        let mut b12 = neo_protocol::payloads::Block::new();
        b12.header.set_index(12);
        reopened
            .try_blockchain_committing_handler(None, &b12, sc12.data_cache(), &[])
            .expect("commit b12");
        sc12.try_commit().expect("store b12");
        reopened.blockchain_committed_handler(None, &b12);

        let (expected12, _) = rebuild_mpt_from_plain_state(&store, 12, false).expect("expected12");
        assert_eq!(reopened.current_root_hash(), Some(expected12.root_hash));
        assert_eq!(reopened.current_root_index(), Some(12));

        // Once height is contiguous again, batch session opening at 13 is allowed.
        let sc13 = StoreCache::new_from_snapshot(store.snapshot());
        assert!(
            reopened
                .try_begin_batch_session(sc13.data_cache(), None, 13)
                .is_some(),
            "contiguous height after rebuild must reopen batch session"
        );
    }

    #[test]
    fn snap_sync_range_proof_verifies_chunks_and_rejects_omission_forgery_and_tamper() {
        let src = seed_plain_store(300);
        let (trusted, _) = rebuild_mpt_from_plain_state(&src, 10, true).expect("build archive");
        let root = trusted.root_hash;
        let src_cache = StoreCache::new(Arc::clone(&src));

        // Download and verify ALL chunks into a brand-new empty destination store.
        let dst: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut cursor = Vec::new();
        let mut total_entries = 0usize;
        let mut chunk_count = 0usize;
        let mut first_chunk_for_tamper = None;
        loop {
            let chunk = build_state_range_proof(&src_cache, root, &cursor, 50).expect("chunk");
            if first_chunk_for_tamper.is_none() {
                first_chunk_for_tamper = Some(chunk.clone());
            }
            let next_cursor =
                verify_and_apply_snap_range(&dst, root, &cursor, &chunk).expect("verify+apply");
            total_entries += chunk.entries.len();
            chunk_count += 1;
            match next_cursor {
                None => {
                    assert!(chunk.is_complete_tail);
                    break;
                }
                Some(c) => cursor = c,
            }
        }
        assert!(chunk_count >= 6);
        assert_eq!(total_entries, 301);

        // Rebuild pruned MPT on destination and assert exact root match!
        let (dst_root, _) = rebuild_mpt_from_plain_state(&dst, 10, false).expect("dst rebuild");
        assert_eq!(dst_root.root_hash, root);

        // Adversarial attack 1: omit an interior key!
        let mut omitted = first_chunk_for_tamper.clone().expect("chunk0");
        omitted.entries.remove(10);
        assert!(
            verify_state_range_proof(root, &omitted).is_err(),
            "omitting an interior entry must fail verification"
        );

        // Adversarial attack 2: alter a value byte!
        let mut altered = first_chunk_for_tamper.clone().expect("chunk0");
        altered.entries[5].1[0] ^= 0xFF;
        assert!(
            verify_state_range_proof(root, &altered).is_err(),
            "altering an entry value must fail verification"
        );

        // Adversarial attack 3: falsely claim complete tail on non-tail chunk!
        let mut fake_tail = first_chunk_for_tamper.clone().expect("chunk0");
        fake_tail.is_complete_tail = true;
        assert!(
            verify_state_range_proof(root, &fake_tail).is_err(),
            "falsely claiming complete tail must fail verification"
        );

        // Adversarial attack 4: skip the very first key by advancing origin gap!
        let mut skipped_first = first_chunk_for_tamper.expect("chunk0");
        skipped_first.entries.remove(0);
        assert!(
            verify_state_range_proof(root, &skipped_first).is_err(),
            "skipping the first entry after origin must fail verification"
        );
    }

    #[test]
    fn snap_sync_handles_inclusive_origin_empty_tails_stale_cleanup_dos_and_max_key_cursor() {
        // 1) next_storage_key boundary semantics at MAX_PROOF_KEY_BYTES (81 bytes in v3.11.6) and all-0xff.
        assert_eq!(next_storage_key(&[0x01]), Some(vec![0x01, 0x00]));
        let last = MAX_PROOF_KEY_BYTES - 1;
        let mut max_minus_one = vec![0xFFu8; MAX_PROOF_KEY_BYTES];
        max_minus_one[last] = 0xFE;
        assert_eq!(
            next_storage_key(&max_minus_one),
            Some(vec![0xFFu8; MAX_PROOF_KEY_BYTES])
        );
        let mut mid_carry = vec![0x10u8; MAX_PROOF_KEY_BYTES];
        mid_carry[last] = 0xFF;
        let mut expected_carry = vec![0x10u8; MAX_PROOF_KEY_BYTES];
        expected_carry[last - 1] = 0x11;
        expected_carry.truncate(last);
        assert_eq!(next_storage_key(&mid_carry), Some(expected_carry));
        assert_eq!(next_storage_key(&[0xFFu8; MAX_PROOF_KEY_BYTES]), None);
        assert_eq!(next_storage_key(&[0x01u8; MAX_PROOF_KEY_BYTES + 1]), None);

        // 2) Inclusive origin (exact existing key & branch slot-16 key) + empty complete tail sharing prefix!
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut sc = StoreCache::new_from_snapshot(store.snapshot());
        let k1 = StorageKey::new(7, vec![0x01]);
        let k2 = StorageKey::new(7, vec![0x01, 0x02, 0x03]);
        sc.try_add(k1.clone(), StorageItem::from_bytes(b"a".to_vec()))
            .expect("k1");
        sc.try_add(k2.clone(), StorageItem::from_bytes(b"b".to_vec()))
            .expect("k2");
        sc.try_commit().expect("commit");
        let (trusted, _) = rebuild_mpt_from_plain_state(&store, 1, true).expect("archive");
        let root = trusted.root_hash;
        let cache = StoreCache::new(Arc::clone(&store));

        // Exact origin == k1 (slot-16 leaf) must be INCLUDED.
        let p_k1 = build_state_range_proof(&cache, root, &k1.to_array(), 1).expect("p_k1");
        assert_eq!(p_k1.entries.len(), 1);
        assert_eq!(p_k1.entries[0].0, k1.to_array());
        assert!(!p_k1.is_complete_tail);
        verify_state_range_proof(root, &p_k1).expect("verify p_k1");

        // Exact origin == k2 (final key) must return k2 with is_complete_tail = true.
        let p_k2 = build_state_range_proof(&cache, root, &k2.to_array(), 5).expect("p_k2");
        assert_eq!(p_k2.entries.len(), 1);
        assert_eq!(p_k2.entries[0].0, k2.to_array());
        assert!(p_k2.is_complete_tail);
        verify_state_range_proof(root, &p_k2).expect("verify p_k2");

        // Origin sharing prefix with k2 (`[..0x01, 0x02, 0x04]`) yields valid empty complete tail.
        let after_k2 = StorageKey::new(7, vec![0x01, 0x02, 0x04]).to_array();
        let p_tail = build_state_range_proof(&cache, root, &after_k2, 5).expect("p_tail");
        assert!(p_tail.entries.is_empty());
        assert!(p_tail.is_complete_tail);
        verify_state_range_proof(root, &p_tail).expect("verify empty complete tail sharing prefix");

        // 3) Empty non-tail on non-empty root rejected (liveness DoS).
        let mut bad_empty = p_tail.clone();
        bad_empty.is_complete_tail = false;
        assert!(verify_state_range_proof(root, &bad_empty).is_err());

        // 4) DoS caps: oversized proof_nodes, oversized value, empty-root with proof_nodes/long origin.
        let empty_root = Trie::<TrieNodeReader<'_>>::empty_root_hash();
        let bad_empty_root = StateRangeProof {
            origin: Vec::new(),
            entries: Vec::new(),
            proof_nodes: vec![vec![0x00]],
            is_complete_tail: true,
        };
        assert!(verify_state_range_proof(empty_root, &bad_empty_root).is_err());
        let bad_origin = StateRangeProof {
            origin: vec![0u8; MAX_PROOF_KEY_BYTES + 1],
            entries: Vec::new(),
            proof_nodes: Vec::new(),
            is_complete_tail: true,
        };
        assert!(verify_state_range_proof(empty_root, &bad_origin).is_err());
        let mut too_many_nodes = p_k2.clone();
        too_many_nodes.proof_nodes = vec![vec![0x01]; MAX_RANGE_PROOF_NODES + 1];
        assert!(verify_state_range_proof(root, &too_many_nodes).is_err());
        let mut huge_val = p_k2.clone();
        huge_val.entries[0].1 = vec![0u8; MAX_VALUE_LENGTH + 1];
        assert!(verify_state_range_proof(root, &huge_val).is_err());

        // 5) verify_and_apply_snap_range clears stale keys inside the proven range & rejects reserved IDs.
        let dst: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let stale_key = StorageKey::new(7, vec![0x01, 0x01]);
        {
            let mut dsc = StoreCache::new_from_snapshot(dst.snapshot());
            dsc.try_add(
                stale_key.clone(),
                StorageItem::from_bytes(b"stale".to_vec()),
            )
            .expect("stale");
            dsc.try_commit().expect("commit stale");
        }
        let full_chunk = build_state_range_proof(&cache, root, &[], 10).expect("full");
        assert_eq!(
            verify_and_apply_snap_range(&dst, root, &[], &full_chunk).expect("apply"),
            None
        );
        let dst_cache = StoreCache::new(Arc::clone(&dst));
        assert!(
            dst_cache.get(&stale_key).is_none(),
            "stale key must be cleared"
        );
        let (rebuilt_dst, _) = rebuild_mpt_from_plain_state(&dst, 1, false).expect("dst rebuilt");
        assert_eq!(rebuilt_dst.root_hash, root);

        // Reserved contract id rejection (`-4`).
        let res_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        {
            let mut rsc = StoreCache::new_from_snapshot(res_store.snapshot());
            rsc.try_add(
                StorageKey::new(-4, vec![0x09]),
                StorageItem::from_bytes(vec![1]),
            )
            .expect("res");
            rsc.try_commit().expect("commit res");
        }
        let res_raw_k = StorageKey::new(-4, vec![0x09]).to_array();
        let mut res_ref = Trie::new(Arc::new(neo_mpt::MemorySnapshot::new()), None, true);
        res_ref.put(&res_raw_k, &[1]).expect("put");
        res_ref.commit().expect("commit");
        let res_root = res_ref.root_hash().expect("root");
        let res_proof = StateRangeProof {
            origin: Vec::new(),
            entries: vec![(res_raw_k, vec![1])],
            proof_nodes: Vec::new(),
            is_complete_tail: true,
        };
        assert!(verify_and_apply_snap_range(&dst, res_root, &[], &res_proof).is_err());

        // 6) Pruned rebuild clears stale `0xf1` path nodes (including when plain state becomes empty).
        let (rebuilt_after_delete, stats_empty) = {
            let mut dsc = StoreCache::new_from_snapshot(dst.snapshot());
            dsc.try_delete(k1).expect("del k1");
            dsc.try_delete(k2).expect("del k2");
            dsc.try_commit().expect("del commit");
            rebuild_mpt_from_plain_state(&dst, 2, false).expect("empty rebuild")
        };
        assert_eq!(rebuilt_after_delete.root_hash, empty_root);
        assert_eq!(stats_empty.nodes_written, 0);
        let path_prefix = StorageKey::from_prefix_and_suffix(
            STATE_ROOT_STORAGE_ID,
            PREFIX_TRIE_NODE,
            &[PATH_NODE_KEY_PREFIX],
        );
        assert!(
            dst.find(Some(&path_prefix), SeekDirection::Forward)
                .next()
                .is_none(),
            "pruned rebuild on empty state must leave zero stale 0xf1 path nodes"
        );
    }
}
