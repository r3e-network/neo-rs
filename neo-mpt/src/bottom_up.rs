//! Single-pass O(N) bottom-up canonical Neo N3 MPT builder (Staged Sync Stage 5).
//!
//! When bootstrapping from plain state (after skipping per-block MPT updates
//! during catch-up) or importing a verified Snap Sync state snapshot, inserting
//! keys one-by-one top-down wastes work resolving hash stubs, splitting
//! extensions, rewriting ancestors, and updating reference counts.
//!
//! Given a strictly sorted slice of `(key, value)` pairs:
//! - every `LeafNode`, `ExtensionNode`, and `BranchNode` is constructed **once**
//!   directly in its final canonical shape,
//! - the longest common prefix of any sorted range is computed in `O(key_len)`
//!   by comparing only the first and last entries,
//! - `Hash256` digests are computed **once** bottom-up (with Rayon subtree
//!   parallelism above [`PARALLEL_BOTTOM_UP_MIN_ITEMS`]),
//! - archive builds (`0xf0`, encoded trailing ref byte `1`) stream straight into a flat
//!   [`MptEncodedNodes`] arena via [`MptStoreSnapshot::put_full_state_nodes_encoded`]
//!   and **must only be opened with `full_state = true`**,
//! - pruned builds (`0xf1`, no refcount tracking; encoded trailing ref byte `1`)
//!   write nodes in lexicographic path order.
//!
//! Output root hashes, serialized nodes, and Merkle proofs are byte-for-byte
//! identical to incremental [`super::Trie`], [`super::PathTrie`], and Neo C# `MPTTrie`.

use super::cache::{MptEncodedNodes, MptEncodedPathNodes, MptStoreSnapshot, NODE_KEY_PREFIX};
use super::error::{MptError, MptResult};
use super::node::{BRANCH_CHILD_COUNT, BRANCH_VALUE_INDEX, MAX_KEY_LENGTH, MAX_VALUE_LENGTH};
use super::node_type::NodeType;
use super::path_trie::{PATH_NODE_KEY_PREFIX, PATH_VALUE_SLOT_SENTINEL};
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use neo_primitives::codec::serializable::helper::get_var_size_bytes;
use neo_primitives::codec::var_int::write_var_int;
#[cfg(feature = "parallel")]
use rayon::prelude::*;
use smallvec::SmallVec;

#[cfg(feature = "parallel")]
const PARALLEL_BOTTOM_UP_MIN_ITEMS: usize = 256;

/// Summary metrics produced by a bottom-up MPT build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BottomUpBuildStats {
    /// Canonical root hash of the built trie (`None` when input was empty).
    pub root_hash: Option<UInt256>,
    /// Total number of leaf key/value pairs encoded.
    pub leaf_count: usize,
    /// Total number of MPT nodes emitted to storage.
    pub nodes_written: usize,
}

struct PreparedEntry<'a> {
    nibble_start: usize,
    nibble_end: usize,
    value: &'a [u8],
}

impl PreparedEntry<'_> {
    #[inline]
    fn nibble_len(&self) -> usize {
        self.nibble_end - self.nibble_start
    }
}

/// Validates input order/bounds and expands all raw keys into one contiguous nibble arena.
fn prepare_entries<'a, K, V>(
    entries: &'a [(K, V)],
    arena: &mut Vec<u8>,
) -> MptResult<Vec<PreparedEntry<'a>>>
where
    K: AsRef<[u8]>,
    V: AsRef<[u8]>,
{
    let mut total_key_bytes = 0usize;
    for (idx, (key, value)) in entries.iter().enumerate() {
        let kb = key.as_ref();
        let vb = value.as_ref();
        if kb.is_empty() {
            return Err(MptError::key(
                "the key cannot be empty; at least one nibble is required",
            ));
        }
        let nibble_len = kb.len().saturating_mul(2);
        if nibble_len > MAX_KEY_LENGTH {
            return Err(MptError::key(format!(
                "key length {nibble_len} exceeds maximum {MAX_KEY_LENGTH}"
            )));
        }
        if vb.len() > MAX_VALUE_LENGTH {
            return Err(MptError::invalid(format!(
                "value length {} exceeds maximum {MAX_VALUE_LENGTH}",
                vb.len()
            )));
        }
        if idx > 0 && entries[idx - 1].0.as_ref() >= kb {
            return Err(MptError::key(
                "bottom-up MPT input must be strictly sorted ascending with no duplicate keys",
            ));
        }
        total_key_bytes += kb.len();
    }

    arena.clear();
    arena.reserve(total_key_bytes * 2);
    let mut prepared = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        let kb = key.as_ref();
        let start = arena.len();
        for &byte in kb {
            arena.push(byte >> 4);
            arena.push(byte & 0x0f);
        }
        prepared.push(PreparedEntry {
            nibble_start: start,
            nibble_end: arena.len(),
            value: value.as_ref(),
        });
    }
    Ok(prepared)
}

#[inline]
fn common_prefix_len(
    nibbles: &[u8],
    first: &PreparedEntry<'_>,
    last: &PreparedEntry<'_>,
    depth: usize,
) -> usize {
    let a = &nibbles[first.nibble_start + depth..first.nibble_end];
    let b = &nibbles[last.nibble_start + depth..last.nibble_end];
    let max_len = a.len().min(b.len());
    let mut i = 0usize;
    while i < max_len && a[i] == b[i] {
        i += 1;
    }
    i
}

#[inline]
fn encode_leaf_body(value: &[u8], out: &mut Vec<u8>) -> UInt256 {
    let start = out.len();
    out.reserve(1 + get_var_size_bytes(value) + 1);
    out.push(NodeType::LeafNode.to_byte());
    write_var_int(value.len() as u64, out);
    out.extend_from_slice(value);
    UInt256::from(Crypto::hash256(&out[start..]))
}

#[inline]
fn encode_extension_body(key_slice: &[u8], child_hash: UInt256, out: &mut Vec<u8>) -> UInt256 {
    let start = out.len();
    out.reserve(1 + get_var_size_bytes(key_slice) + 1 + 32 + 1);
    out.push(NodeType::ExtensionNode.to_byte());
    write_var_int(key_slice.len() as u64, out);
    out.extend_from_slice(key_slice);
    out.push(NodeType::HashNode.to_byte());
    out.extend_from_slice(child_hash.as_ref());
    UInt256::from(Crypto::hash256(&out[start..]))
}

#[inline]
fn encode_branch_body(
    child_hashes: &[Option<UInt256>; BRANCH_CHILD_COUNT],
    out: &mut Vec<u8>,
) -> UInt256 {
    let non_empty = child_hashes.iter().filter(|h| h.is_some()).count();
    let start = out.len();
    out.reserve(1 + non_empty * 33 + (BRANCH_CHILD_COUNT - non_empty) + 1);
    out.push(NodeType::BranchNode.to_byte());
    for slot in child_hashes {
        if let Some(h) = slot {
            out.push(NodeType::HashNode.to_byte());
            out.extend_from_slice(h.as_ref());
        } else {
            out.push(NodeType::Empty.to_byte());
        }
    }
    UInt256::from(Crypto::hash256(&out[start..]))
}

use std::collections::HashSet;
use std::hash::{BuildHasherDefault, Hasher};

/// Zero-overhead identity hasher for 32-byte SHA-256d `UInt256` keys.
#[derive(Default)]
struct UInt256PrefixHasher(u64);

impl Hasher for UInt256PrefixHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut buf = [0u8; 8];
        let n = bytes.len().min(8);
        buf[..n].copy_from_slice(&bytes[..n]);
        self.0 = u64::from_le_bytes(buf);
    }
}

/// Deduplicates content-addressed `(hash, bytes)` entries in place.
fn dedup_encoded_nodes(encoded: &mut MptEncodedNodes) {
    let mut seen: HashSet<UInt256, BuildHasherDefault<UInt256PrefixHasher>> =
        HashSet::with_capacity_and_hasher(encoded.len(), BuildHasherDefault::default());
    encoded.retain(|hash| seen.insert(*hash));
}

/// Builds a canonical archive hash-addressed MPT (`0xf0 || hash`, trailing ref byte `1`)
/// directly from strictly sorted `(key, value)` entries in a single O(N) pass.
///
/// Output nodes carry a hardcoded reference byte `1` (identical to archive
/// `Trie::flush_fast_node`) and **must only be opened with `full_state = true`**,
/// never with hash-addressed pruned `Trie::new(..., false)`. Duplicate
/// content-addressed subtrees/leaves are deduplicated before flushing so
/// [`BottomUpBuildStats::nodes_written`] reflects unique persisted nodes.
///
/// # Errors
///
/// Returns an error for empty/oversized/unsorted/duplicate keys, oversized
/// values, or backend write failures.
pub fn build_hash_trie_bottom_up<S, K, V>(
    store: &S,
    entries: &[(K, V)],
) -> MptResult<BottomUpBuildStats>
where
    S: MptStoreSnapshot,
    K: AsRef<[u8]>,
    V: AsRef<[u8]>,
{
    if entries.is_empty() {
        return Ok(BottomUpBuildStats {
            root_hash: None,
            leaf_count: 0,
            nodes_written: 0,
        });
    }
    let mut arena = Vec::new();
    let prepared = prepare_entries(entries, &mut arena)?;
    #[cfg(feature = "parallel")]
    let budget = if prepared.len() >= PARALLEL_BOTTOM_UP_MIN_ITEMS {
        rayon::current_num_threads().saturating_mul(2).max(4)
    } else {
        0
    };
    #[cfg(not(feature = "parallel"))]
    let budget = 0;

    let mut chunks: Vec<MptEncodedNodes> = Vec::new();
    let mut root_chunk = if budget > 1 {
        MptEncodedNodes::with_capacity(64)
    } else {
        MptEncodedNodes::with_capacity(prepared.len().saturating_mul(2))
    };
    let root_hash = build_hash_node(&arena, &prepared, 0, budget, &mut root_chunk, &mut chunks)?;
    // The encoded chunks own their bytes. Release expanded keys and leaf
    // descriptors before allocating the merged archive and its dedup table.
    let leaf_count = prepared.len();
    drop((prepared, arena));
    if !root_chunk.is_empty() {
        chunks.push(root_chunk);
    }
    let mut encoded = if chunks.len() == 1 {
        chunks.pop().unwrap()
    } else {
        let total_entries: usize = chunks.iter().map(MptEncodedNodes::len).sum();
        let total_bytes: usize = chunks.iter().map(MptEncodedNodes::total_value_bytes).sum();
        let mut merged = MptEncodedNodes::new();
        merged.reserve(total_entries, total_bytes);
        for chunk in chunks {
            merged.append(&chunk);
        }
        merged
    };
    dedup_encoded_nodes(&mut encoded);
    let nodes_written = encoded.len();
    store.put_full_state_nodes_encoded(NODE_KEY_PREFIX, &encoded)?;
    Ok(BottomUpBuildStats {
        root_hash: Some(root_hash),
        leaf_count,
        nodes_written,
    })
}

#[cfg_attr(not(feature = "parallel"), allow(clippy::only_used_in_recursion))]
fn build_hash_node(
    nibbles: &[u8],
    items: &[PreparedEntry<'_>],
    depth: usize,
    split_budget: usize,
    out: &mut MptEncodedNodes,
    chunks: &mut Vec<MptEncodedNodes>,
) -> MptResult<UInt256> {
    if items.len() == 1 {
        let item = &items[0];
        let rem = &nibbles[item.nibble_start + depth..item.nibble_end];
        let leaf_start = out.bytes.len();
        let leaf_hash = encode_leaf_body(item.value, &mut out.bytes);
        out.bytes.push(1u8); // reference = 1
        out.entries.push((leaf_hash, leaf_start, out.bytes.len()));
        if rem.is_empty() {
            return Ok(leaf_hash);
        }
        let ext_start = out.bytes.len();
        let ext_hash = encode_extension_body(rem, leaf_hash, &mut out.bytes);
        out.bytes.push(1u8);
        out.entries.push((ext_hash, ext_start, out.bytes.len()));
        return Ok(ext_hash);
    }

    let lcp = common_prefix_len(nibbles, &items[0], &items[items.len() - 1], depth);
    if lcp > 0 {
        let prefix = &nibbles[items[0].nibble_start + depth..items[0].nibble_start + depth + lcp];
        let child_hash = build_hash_node(nibbles, items, depth + lcp, split_budget, out, chunks)?;
        let ext_start = out.bytes.len();
        let ext_hash = encode_extension_body(prefix, child_hash, &mut out.bytes);
        out.bytes.push(1u8);
        out.entries.push((ext_hash, ext_start, out.bytes.len()));
        return Ok(ext_hash);
    }

    let mut child_hashes: [Option<UInt256>; BRANCH_CHILD_COUNT] = [None; BRANCH_CHILD_COUNT];
    let mut cursor = 0usize;
    let value_leaf = if items[0].nibble_len() == depth {
        cursor = 1;
        Some(&items[0])
    } else {
        None
    };

    let mut ranges: [(usize, usize, usize); 16] = [(0, 0, 0); 16];
    let mut branch_count = 0usize;
    for nibble in 0u8..16 {
        let start = cursor;
        while cursor < items.len() && nibbles[items[cursor].nibble_start + depth] == nibble {
            cursor += 1;
        }
        if cursor > start {
            ranges[branch_count] = (nibble as usize, start, cursor);
            branch_count += 1;
        }
    }

    if let Some(leaf) = value_leaf {
        let leaf_start = out.bytes.len();
        let leaf_hash = encode_leaf_body(leaf.value, &mut out.bytes);
        out.bytes.push(1u8);
        out.entries.push((leaf_hash, leaf_start, out.bytes.len()));
        child_hashes[BRANCH_VALUE_INDEX] = Some(leaf_hash);
    }

    #[cfg(feature = "parallel")]
    let use_parallel_branch =
        split_budget > 1 && items.len() >= PARALLEL_BOTTOM_UP_MIN_ITEMS && branch_count >= 2;
    #[cfg(not(feature = "parallel"))]
    let use_parallel_branch = false;
    if use_parallel_branch {
        #[cfg(feature = "parallel")]
        {
            let total_items = items.len();
            let active = &ranges[..branch_count];
            // Distribute split budget proportionally without intermediate arena copies:
            // leaf workers stream into one `MptEncodedNodes` chunk each, and chunks
            // bubble up via O(1) `Vec` moves to a single flat merge at the root.
            let results: Vec<MptResult<(usize, UInt256, Vec<MptEncodedNodes>)>> = active
                .par_iter()
                .map(|&(slot, start, end)| {
                    let child_len = end - start;
                    let child_budget = if child_len >= PARALLEL_BOTTOM_UP_MIN_ITEMS * 4
                        && child_len.saturating_mul(4) >= total_items
                    {
                        ((split_budget * child_len) / total_items).max(2)
                    } else {
                        0
                    };
                    let mut local = if child_budget > 1 {
                        MptEncodedNodes::with_capacity(32)
                    } else {
                        MptEncodedNodes::with_capacity(child_len.saturating_mul(2))
                    };
                    let mut local_chunks = Vec::new();
                    let h = build_hash_node(
                        nibbles,
                        &items[start..end],
                        depth + 1,
                        child_budget,
                        &mut local,
                        &mut local_chunks,
                    )?;
                    if !local.is_empty() {
                        local_chunks.push(local);
                    }
                    Ok((slot, h, local_chunks))
                })
                .collect();
            for res in results {
                let (slot, h, mut local_chunks) = res?;
                child_hashes[slot] = Some(h);
                chunks.append(&mut local_chunks);
            }
        }
    } else {
        for &(slot, start, end) in &ranges[..branch_count] {
            let h = build_hash_node(
                nibbles,
                &items[start..end],
                depth + 1,
                split_budget,
                out,
                chunks,
            )?;
            child_hashes[slot] = Some(h);
        }
    }

    let branch_start = out.bytes.len();
    let branch_hash = encode_branch_body(&child_hashes, &mut out.bytes);
    out.bytes.push(1u8);
    out.entries
        .push((branch_hash, branch_start, out.bytes.len()));
    Ok(branch_hash)
}

/// Builds a canonical pruned path-addressed MPT (`0xf1 || edge_path`, no refcount
/// tracking; encoded trailing ref byte `1` matching `PathTrie`) directly from
/// strictly sorted `(key, value)` entries in a single O(N) pass with Rayon
/// subtree parallelism and zero-copy flat `MptEncodedPathNodes` chunk streaming.
///
/// # Errors
///
/// Returns an error for empty/oversized/unsorted/duplicate keys, oversized
/// values, or backend write failures.
pub fn build_path_trie_bottom_up<S, K, V>(
    store: &S,
    entries: &[(K, V)],
) -> MptResult<BottomUpBuildStats>
where
    S: MptStoreSnapshot,
    K: AsRef<[u8]>,
    V: AsRef<[u8]>,
{
    if entries.is_empty() {
        return Ok(BottomUpBuildStats {
            root_hash: None,
            leaf_count: 0,
            nodes_written: 0,
        });
    }
    let mut arena = Vec::new();
    let prepared = prepare_entries(entries, &mut arena)?;
    #[cfg(feature = "parallel")]
    let split_budget = if prepared.len() >= PARALLEL_BOTTOM_UP_MIN_ITEMS {
        rayon::current_num_threads().saturating_mul(2).max(4)
    } else {
        0
    };
    #[cfg(not(feature = "parallel"))]
    let split_budget = 0usize;

    let mut chunks: Vec<MptEncodedPathNodes> = Vec::new();
    let mut root_chunk = if split_budget > 1 {
        MptEncodedPathNodes::with_capacity(64)
    } else {
        MptEncodedPathNodes::with_capacity(prepared.len().saturating_mul(2))
    };
    let mut cur_path: SmallVec<[u8; 64]> = SmallVec::new();
    let root_hash = build_path_node(
        &arena,
        &prepared,
        0,
        split_budget,
        &mut cur_path,
        &mut root_chunk,
        &mut chunks,
    )?;
    // Stage one owned chunk at a time so neither key scratch nor consumed
    // chunks stay live alongside the growing store write batch.
    let leaf_count = prepared.len();
    drop((prepared, arena));
    if !root_chunk.is_empty() {
        chunks.push(root_chunk);
    }
    let mut nodes_written = 0usize;
    for chunk in chunks {
        nodes_written += chunk.len();
        store.put_path_nodes_encoded(&chunk)?;
    }
    Ok(BottomUpBuildStats {
        root_hash: Some(root_hash),
        leaf_count,
        nodes_written,
    })
}

#[cfg_attr(
    not(feature = "parallel"),
    expect(
        clippy::only_used_in_recursion,
        reason = "only parallel branches consume the split budget and collect child chunks"
    )
)]
fn build_path_node(
    nibbles: &[u8],
    items: &[PreparedEntry<'_>],
    depth: usize,
    split_budget: usize,
    cur_path: &mut SmallVec<[u8; 64]>,
    out: &mut MptEncodedPathNodes,
    chunks: &mut Vec<MptEncodedPathNodes>,
) -> MptResult<UInt256> {
    if items.len() == 1 {
        let item = &items[0];
        let rem = &nibbles[item.nibble_start + depth..item.nibble_end];
        let leaf_start = out.begin_value(1 + get_var_size_bytes(item.value) + 1);
        let leaf_hash = encode_leaf_body(item.value, out.buf_mut());
        out.buf_mut().push(1u8);
        if rem.is_empty() {
            out.finish_node(leaf_start, PATH_NODE_KEY_PREFIX, cur_path)?;
            return Ok(leaf_hash);
        }
        let prev_len = cur_path.len();
        cur_path.extend_from_slice(rem);
        out.finish_node(leaf_start, PATH_NODE_KEY_PREFIX, cur_path)?;
        cur_path.truncate(prev_len);

        let ext_start = out.begin_value(1 + get_var_size_bytes(rem) + 33 + 1);
        let ext_hash = encode_extension_body(rem, leaf_hash, out.buf_mut());
        out.buf_mut().push(1u8);
        out.finish_node(ext_start, PATH_NODE_KEY_PREFIX, cur_path)?;
        return Ok(ext_hash);
    }

    let lcp = common_prefix_len(nibbles, &items[0], &items[items.len() - 1], depth);
    if lcp > 0 {
        let prefix = &nibbles[items[0].nibble_start + depth..items[0].nibble_start + depth + lcp];
        let prev_len = cur_path.len();
        cur_path.extend_from_slice(prefix);
        let child_hash = build_path_node(
            nibbles,
            items,
            depth + lcp,
            split_budget,
            cur_path,
            out,
            chunks,
        )?;
        cur_path.truncate(prev_len);

        let ext_start = out.begin_value(1 + get_var_size_bytes(prefix) + 33 + 1);
        let ext_hash = encode_extension_body(prefix, child_hash, out.buf_mut());
        out.buf_mut().push(1u8);
        out.finish_node(ext_start, PATH_NODE_KEY_PREFIX, cur_path)?;
        return Ok(ext_hash);
    }

    let mut child_hashes: [Option<UInt256>; BRANCH_CHILD_COUNT] = [None; BRANCH_CHILD_COUNT];
    let mut cursor = 0usize;
    let value_leaf = if items[0].nibble_len() == depth {
        cursor = 1;
        Some(&items[0])
    } else {
        None
    };

    let mut ranges: [(u8, usize, usize); 16] = [(0, 0, 0); 16];
    let mut branch_count = 0usize;
    for nibble in 0u8..16 {
        let start = cursor;
        while cursor < items.len() && nibbles[items[cursor].nibble_start + depth] == nibble {
            cursor += 1;
        }
        if cursor > start {
            ranges[branch_count] = (nibble, start, cursor);
            branch_count += 1;
        }
    }

    if let Some(leaf) = value_leaf {
        cur_path.push(PATH_VALUE_SLOT_SENTINEL);
        let leaf_start = out.begin_value(1 + get_var_size_bytes(leaf.value) + 1);
        let leaf_hash = encode_leaf_body(leaf.value, out.buf_mut());
        out.buf_mut().push(1u8);
        out.finish_node(leaf_start, PATH_NODE_KEY_PREFIX, cur_path)?;
        cur_path.pop();
        child_hashes[BRANCH_VALUE_INDEX] = Some(leaf_hash);
    }

    #[cfg(feature = "parallel")]
    let use_parallel_branch =
        split_budget > 1 && items.len() >= PARALLEL_BOTTOM_UP_MIN_ITEMS && branch_count >= 2;
    #[cfg(not(feature = "parallel"))]
    let use_parallel_branch = false;

    if use_parallel_branch {
        #[cfg(feature = "parallel")]
        {
            let total_items = items.len();
            let active = &ranges[..branch_count];
            let base_path: &[u8] = cur_path.as_slice();
            let results: Vec<MptResult<(usize, UInt256, Vec<MptEncodedPathNodes>)>> = active
                .par_iter()
                .map(|&(nibble, start, end)| {
                    let child_len = end - start;
                    let child_budget = if child_len >= PARALLEL_BOTTOM_UP_MIN_ITEMS * 4
                        && child_len.saturating_mul(4) >= total_items
                    {
                        ((split_budget * child_len) / total_items).max(2)
                    } else {
                        0
                    };
                    let mut local_path: SmallVec<[u8; 64]> =
                        SmallVec::with_capacity(base_path.len() + 16);
                    local_path.extend_from_slice(base_path);
                    local_path.push(nibble);
                    let mut local = if child_budget > 1 {
                        MptEncodedPathNodes::with_capacity(32)
                    } else {
                        MptEncodedPathNodes::with_capacity(child_len.saturating_mul(2))
                    };
                    let mut local_chunks = Vec::new();
                    let h = build_path_node(
                        nibbles,
                        &items[start..end],
                        depth + 1,
                        child_budget,
                        &mut local_path,
                        &mut local,
                        &mut local_chunks,
                    )?;
                    if !local.is_empty() {
                        local_chunks.push(local);
                    }
                    Ok((nibble as usize, h, local_chunks))
                })
                .collect();
            for res in results {
                let (slot, h, mut local_chunks) = res?;
                child_hashes[slot] = Some(h);
                chunks.append(&mut local_chunks);
            }
        }
    } else {
        for &(nibble, start, end) in &ranges[..branch_count] {
            cur_path.push(nibble);
            let h = build_path_node(
                nibbles,
                &items[start..end],
                depth + 1,
                split_budget,
                cur_path,
                out,
                chunks,
            )?;
            cur_path.pop();
            child_hashes[nibble as usize] = Some(h);
        }
    }

    let branch_start = out.begin_value(1 + BRANCH_CHILD_COUNT * 33 + 1);
    let branch_hash = encode_branch_body(&child_hashes, out.buf_mut());
    out.buf_mut().push(1u8);
    out.finish_node(branch_start, PATH_NODE_KEY_PREFIX, cur_path)?;
    Ok(branch_hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemorySnapshot, PathTrie, Trie};
    use std::sync::Arc;

    #[test]
    fn bottom_up_hash_and_path_match_incremental_tries_on_mixed_prefixes() {
        // Construct diverse sorted entries exercising: single-key root, prefix
        // collisions (branch slot-16 leaves), 1-nibble & multi-nibble extensions,
        // and >256 items (triggers Rayon parallel branch construction).
        let mut items: Vec<(Vec<u8>, Vec<u8>)> = vec![
            (vec![0x01], vec![0xAA]),
            (vec![0x01, 0x02], vec![0xBB, 0xCC]),
            (vec![0x01, 0x02, 0x03], vec![]),
            (vec![0x01, 0x02, 0x04], vec![0xDD; 40]),
        ];
        for i in 0u16..600 {
            let mut k = vec![0x10 + (i % 16) as u8];
            k.extend_from_slice(&i.to_be_bytes());
            items.push((k, format!("val-{i}").into_bytes()));
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));

        // 1) Reference incremental hash-addressed Trie.
        let ref_store = Arc::new(MemorySnapshot::new());
        let mut ref_trie = Trie::new(Arc::clone(&ref_store), None, true);
        for (k, v) in &items {
            ref_trie.put(k, v).expect("ref put");
        }
        ref_trie.commit().expect("ref commit");
        let expected_root = ref_trie.root_hash().expect("expected root");

        // 2) Bottom-up hash-addressed build.
        let bu_hash_store = Arc::new(MemorySnapshot::new());
        let hash_stats =
            build_hash_trie_bottom_up(bu_hash_store.as_ref(), &items).expect("bu hash");
        assert_eq!(hash_stats.root_hash, Some(expected_root));
        assert_eq!(hash_stats.leaf_count, items.len());
        let mut verify_hash = Trie::new(Arc::clone(&bu_hash_store), Some(expected_root), true);
        for (k, v) in &items {
            assert_eq!(verify_hash.get(k).expect("get"), Some(v.clone()));
        }

        // 3) Bottom-up path-addressed build + proof parity.
        let bu_path_store = Arc::new(MemorySnapshot::new());
        let path_stats =
            build_path_trie_bottom_up(bu_path_store.as_ref(), &items).expect("bu path");
        assert_eq!(path_stats.root_hash, Some(expected_root));
        assert_eq!(path_stats.leaf_count, items.len());
        let mut verify_path = PathTrie::open_verified(Arc::clone(&bu_path_store), expected_root)
            .expect("open")
            .expect("verified");
        for (k, v) in &items {
            assert_eq!(verify_path.get(k).expect("path get"), Some(v.clone()));
        }
        // Proof from bottom-up path trie must match reference hash trie exactly.
        let probe_key = &items[2].0; // slot-16 / prefix key!
        let ref_proof = ref_trie
            .try_get_proof(probe_key)
            .expect("ref proof")
            .expect("some");
        let path_proof = verify_path
            .try_get_proof(probe_key)
            .expect("path proof")
            .expect("some");
        assert_eq!(path_proof, ref_proof);
    }

    #[test]
    fn bottom_up_handles_empty_single_and_rejects_unsorted_or_duplicate() {
        let store = MemorySnapshot::new();
        let empty: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let stats = build_hash_trie_bottom_up(&store, &empty).expect("empty");
        assert_eq!(stats.root_hash, None);
        assert_eq!(stats.nodes_written, 0);

        let single = vec![(vec![0xAB, 0xCD], vec![1, 2, 3])];
        let mut ref_trie = Trie::new(Arc::new(MemorySnapshot::new()), None, true);
        ref_trie.put(&single[0].0, &single[0].1).expect("put");
        ref_trie.commit().expect("commit");
        let hash_stats = build_hash_trie_bottom_up(&store, &single).expect("single hash");
        assert_eq!(hash_stats.root_hash, ref_trie.root_hash());

        let path_store = MemorySnapshot::new();
        let path_stats = build_path_trie_bottom_up(&path_store, &single).expect("single path");
        assert_eq!(path_stats.root_hash, ref_trie.root_hash());

        let dup = vec![(vec![0x01], vec![1]), (vec![0x01], vec![2])];
        assert!(build_hash_trie_bottom_up(&store, &dup).is_err());
        let unsorted = vec![(vec![0x02], vec![1]), (vec![0x01], vec![2])];
        assert!(build_path_trie_bottom_up(&path_store, &unsorted).is_err());
    }

    #[test]
    fn bottom_up_preserves_cross_chunk_dedup_and_distinct_paths() {
        // All 16 subtrees are identical. At the parallel threshold each is
        // encoded separately, but archive deduplication must still be global.
        let items: Vec<_> = (0..=u8::MAX).map(|k| ([k], [0x42u8])).collect();
        let archive = build_hash_trie_bottom_up(&MemorySnapshot::new(), &items).unwrap();
        let pruned = build_path_trie_bottom_up(&MemorySnapshot::new(), &items).unwrap();
        assert!(archive.root_hash.is_some());
        assert_eq!(archive.root_hash, pruned.root_hash);
        assert_eq!(archive.leaf_count, items.len());
        assert_eq!(pruned.leaf_count, items.len());
        assert_eq!(archive.nodes_written, 3); // One leaf, one shared branch and the root.
        assert_eq!(pruned.nodes_written, 256 + 16 + 1);
    }

    #[test]
    fn bottom_up_deduplicates_identical_leaves_and_handles_max_68_byte_keys() {
        // 1) Duplicate leaf values collapse to one unique node in `0xf0`.
        let shared_val = vec![0x42u8; 8];
        let dup_val_entries: Vec<(Vec<u8>, Vec<u8>)> = (0u8..16)
            .map(|i| (vec![0x01, i], shared_val.clone()))
            .collect();
        let store = Arc::new(MemorySnapshot::new());
        let stats = build_hash_trie_bottom_up(store.as_ref(), &dup_val_entries).expect("dedup");
        // 1 shared leaf + 1 branch + 1 extension = 3 unique nodes (instead of 18).
        assert_eq!(stats.nodes_written, 3);
        let mut trie = Trie::new(Arc::clone(&store), stats.root_hash, true);
        for (k, v) in &dup_val_entries {
            assert_eq!(trie.get(k).expect("get"), Some(v.clone()));
        }

        // 2) Max-length (68-byte / 136-nibble) branching keys fit safely on worker stacks.
        let mut max_entries = Vec::new();
        for i in 0u16..300 {
            let mut k = vec![0xABu8; MAX_KEY_LENGTH / 2];
            let pos = (i % 64) as usize;
            k[pos] = k[pos].wrapping_add((i / 64) as u8 + 1);
            k[66] = (i >> 8) as u8;
            k[67] = i as u8;
            max_entries.push((k, vec![i as u8]));
        }
        max_entries.sort_by(|a, b| a.0.cmp(&b.0));
        max_entries.dedup_by(|a, b| a.0 == b.0);
        let mut ref_trie = Trie::new(Arc::new(MemorySnapshot::new()), None, true);
        for (k, v) in &max_entries {
            ref_trie.put(k, v).expect("ref put");
        }
        ref_trie.commit().expect("ref commit");
        let max_hash_store = Arc::new(MemorySnapshot::new());
        let max_stats =
            build_hash_trie_bottom_up(max_hash_store.as_ref(), &max_entries).expect("max hash");
        assert_eq!(max_stats.root_hash, ref_trie.root_hash());
        let max_path_store = Arc::new(MemorySnapshot::new());
        let max_path_stats =
            build_path_trie_bottom_up(max_path_store.as_ref(), &max_entries).expect("max path");
        assert_eq!(max_path_stats.root_hash, ref_trie.root_hash());
    }
}
