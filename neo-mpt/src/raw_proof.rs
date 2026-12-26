#![allow(unsafe_code)]
//! Zero-`Node` raw-byte Merkle Patricia Trie lookup and proof extraction.
//!
//! Walks persisted `[0xf1, path...]` (pruned `PathTrie`) and `[0xf0, hash]`
//! (archive `Trie`) node bytes directly via a bounds-checked pointer cursor
//! without allocating `Node` structs, `Box<[Node; 17]>`, or re-serializing
//! visited nodes into wire format.

use crate::cache::{MptStoreSnapshot, NODE_KEY_PREFIX};
use crate::error::{MptError, MptResult};
use crate::node::{BRANCH_CHILD_COUNT, BRANCH_VALUE_INDEX, MAX_KEY_LENGTH, MAX_VALUE_LENGTH};
use crate::node_type::NodeType;
use crate::path_trie::PATH_NODE_KEY_PREFIX;
use crate::proof_wire::StateProof;
use core::mem::MaybeUninit;
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use smallvec::SmallVec;

const MAX_TRAVERSAL_STEPS: usize = MAX_KEY_LENGTH * 2 + 4;

struct RawNodeCursor<'a> {
    base: *const u8,
    cur: *const u8,
    end: *const u8,
    _marker: core::marker::PhantomData<&'a [u8]>,
}

impl<'a> RawNodeCursor<'a> {
    #[inline(always)]
    fn new(raw: &'a [u8]) -> Self {
        let base = raw.as_ptr();
        // SAFETY: `raw.len()` stays within the slice's allocation.
        let end = unsafe { base.add(raw.len()) };
        Self {
            base,
            cur: base,
            end,
            _marker: core::marker::PhantomData,
        }
    }

    #[inline(always)]
    fn offset(&self) -> usize {
        // SAFETY: `self.base <= self.cur` within the same slice allocation.
        unsafe { self.cur.offset_from(self.base) as usize }
    }

    #[inline(always)]
    fn remaining(&self) -> usize {
        // SAFETY: `self.cur <= self.end` within the same slice allocation.
        unsafe { self.end.offset_from(self.cur) as usize }
    }

    #[inline(always)]
    fn is_eof(&self) -> bool {
        self.cur == self.end
    }

    #[inline(always)]
    fn read_byte(&mut self) -> MptResult<u8> {
        if self.cur >= self.end {
            return Err(MptError::invalid("truncated stored MPT node"));
        }
        // SAFETY: `self.cur < self.end` was just verified.
        unsafe {
            let b = *self.cur;
            self.cur = self.cur.add(1);
            Ok(b)
        }
    }

    #[inline(always)]
    fn read_var_int(&mut self, max: u64) -> MptResult<usize> {
        let first = self.read_byte()?;
        let val = if first < 0xFD {
            u64::from(first)
        } else if first == 0xFD {
            if self.remaining() < 2 {
                return Err(MptError::invalid("truncated stored MPT node"));
            }
            // SAFETY: `self.remaining() >= 2`.
            let v = unsafe {
                let raw = core::ptr::read_unaligned(self.cur.cast::<u16>());
                self.cur = self.cur.add(2);
                u16::from_le(raw)
            };
            u64::from(v)
        } else if first == 0xFE {
            if self.remaining() < 4 {
                return Err(MptError::invalid("truncated stored MPT node"));
            }
            // SAFETY: `self.remaining() >= 4`.
            let v = unsafe {
                let raw = core::ptr::read_unaligned(self.cur.cast::<u32>());
                self.cur = self.cur.add(4);
                u32::from_le(raw)
            };
            u64::from(v)
        } else {
            if self.remaining() < 8 {
                return Err(MptError::invalid("truncated stored MPT node"));
            }
            // SAFETY: `self.remaining() >= 8`.
            unsafe {
                let raw = core::ptr::read_unaligned(self.cur.cast::<u64>());
                self.cur = self.cur.add(8);
                u64::from_le(raw)
            }
        };
        if val > max {
            return Err(MptError::invalid("stored MPT node length exceeds limit"));
        }
        Ok(val as usize)
    }

    #[inline(always)]
    fn take_slice(&mut self, len: usize) -> MptResult<&'a [u8]> {
        if self.remaining() < len {
            return Err(MptError::invalid("truncated stored MPT node"));
        }
        // SAFETY: `self.remaining() >= len` guarantees `cur..cur + len` is valid.
        unsafe {
            let s = core::slice::from_raw_parts(self.cur, len);
            self.cur = self.cur.add(len);
            Ok(s)
        }
    }

    #[inline(always)]
    fn read_hash(&mut self) -> MptResult<UInt256> {
        if self.remaining() < 32 {
            return Err(MptError::invalid("truncated stored MPT node"));
        }
        // SAFETY: `self.remaining() >= 32`.
        let bytes = unsafe {
            let b = core::ptr::read_unaligned(self.cur.cast::<[u8; 32]>());
            self.cur = self.cur.add(32);
            b
        };
        Ok(UInt256::from(bytes))
    }
}

enum RawStep<'a> {
    FoundLeaf(&'a [u8]),
    NotFound,
    NextBranch {
        edge: u8,
        child_hash: UInt256,
        advance: usize,
    },
    NextExtension {
        edge: &'a [u8],
        child_hash: UInt256,
    },
}

/// Parses one raw stored MPT node (with optional trailing `reference` varint for
/// `[0xf0]` hash-addressed nodes) and returns `(body_len_without_ref, step)`.
#[inline]
fn parse_raw_node<'a>(
    raw: &'a [u8],
    rem: &[u8],
    has_trailing_ref: bool,
) -> MptResult<(usize, RawStep<'a>)> {
    let mut cursor = RawNodeCursor::new(raw);
    let node_type = NodeType::from_byte(cursor.read_byte()?)
        .map_err(|e| MptError::invalid(format!("invalid stored MPT node type: {e}")))?;

    let (body_len, step) = match node_type {
        NodeType::LeafNode => {
            let len = cursor.read_var_int(MAX_VALUE_LENGTH as u64)?;
            let value = cursor.take_slice(len)?;
            let body_len = cursor.offset();
            if has_trailing_ref {
                let _ = cursor.read_var_int(u64::from(u32::MAX))?;
            }
            if !cursor.is_eof() {
                return Err(MptError::invalid("stored MPT leaf carries trailing bytes"));
            }
            let step = if rem.is_empty() {
                RawStep::FoundLeaf(value)
            } else {
                RawStep::NotFound
            };
            (body_len, step)
        }
        NodeType::Empty => {
            let body_len = cursor.offset();
            if !cursor.is_eof() {
                return Err(MptError::invalid(
                    "stored MPT empty node carries trailing bytes",
                ));
            }
            (body_len, RawStep::NotFound)
        }
        NodeType::HashNode => {
            return Err(MptError::invalid("stored MPT node cannot be a hash node"));
        }
        NodeType::ExtensionNode => {
            let ext_len = cursor.read_var_int(MAX_KEY_LENGTH as u64)?;
            if ext_len == 0 {
                return Err(MptError::invalid("extension node key cannot be empty"));
            }
            let ext_key = cursor.take_slice(ext_len)?;
            let child_type = NodeType::from_byte(cursor.read_byte()?)
                .map_err(|e| MptError::invalid(format!("invalid extension child type: {e}")))?;
            let next_hash = match child_type {
                NodeType::Empty => None,
                NodeType::HashNode => Some(cursor.read_hash()?),
                _ => {
                    return Err(MptError::invalid(
                        "serialized MPT child must be Empty or HashNode",
                    ));
                }
            };
            let body_len = cursor.offset();
            if has_trailing_ref {
                let _ = cursor.read_var_int(u64::from(u32::MAX))?;
            }
            if !cursor.is_eof() {
                return Err(MptError::invalid(
                    "stored MPT extension carries trailing bytes",
                ));
            }
            let step = if rem.starts_with(ext_key)
                && let Some(child_hash) = next_hash
            {
                RawStep::NextExtension {
                    edge: ext_key,
                    child_hash,
                }
            } else {
                RawStep::NotFound
            };
            (body_len, step)
        }
        NodeType::BranchNode => {
            let (target_idx, advance) = if rem.is_empty() {
                (BRANCH_VALUE_INDEX, 0usize)
            } else {
                (rem[0] as usize, 1usize)
            };
            let mut target_hash = None;
            for idx in 0..BRANCH_CHILD_COUNT {
                let child_type = NodeType::from_byte(cursor.read_byte()?)
                    .map_err(|e| MptError::invalid(format!("invalid branch child type: {e}")))?;
                match child_type {
                    NodeType::Empty => {}
                    NodeType::HashNode => {
                        let h = cursor.read_hash()?;
                        if idx == target_idx {
                            target_hash = Some(h);
                        }
                    }
                    _ => {
                        return Err(MptError::invalid(
                            "serialized MPT child must be Empty or HashNode",
                        ));
                    }
                }
            }
            let body_len = cursor.offset();
            if has_trailing_ref {
                let _ = cursor.read_var_int(u64::from(u32::MAX))?;
            }
            if !cursor.is_eof() {
                return Err(MptError::invalid(
                    "stored MPT branch carries trailing bytes",
                ));
            }
            let step = match target_hash {
                Some(child_hash) => RawStep::NextBranch {
                    edge: target_idx as u8,
                    child_hash,
                    advance,
                },
                None => RawStep::NotFound,
            };
            (body_len, step)
        }
    };
    Ok((body_len, step))
}

#[inline]
fn encode_nibbles<'a>(
    key: &[u8],
    buf: &'a mut MaybeUninit<[u8; MAX_KEY_LENGTH]>,
) -> MptResult<&'a [u8]> {
    if key.is_empty() {
        return Err(MptError::key(
            "the key cannot be empty; at least one nibble is required",
        ));
    }
    let nibble_len = key.len().saturating_mul(2);
    if nibble_len > MAX_KEY_LENGTH {
        return Err(MptError::key(format!(
            "key length {nibble_len} exceeds maximum {MAX_KEY_LENGTH}"
        )));
    }
    // SAFETY: `nibble_len == key.len() * 2 <= MAX_KEY_LENGTH`, so writing `2 * key.len()`
    // nibbles into `buf` is strictly in-bounds and fully initializes `..nibble_len`.
    Ok(unsafe {
        let dst = buf.as_mut_ptr().cast::<u8>();
        for (i, &byte) in key.iter().enumerate() {
            dst.add(i * 2).write(byte >> 4);
            dst.add(i * 2 + 1).write(byte & 0x0f);
        }
        core::slice::from_raw_parts(dst, nibble_len)
    })
}

#[inline]
fn encode_proof_arena(key: &[u8], arena: &[u8], spans: &[(usize, usize)]) -> MptResult<Vec<u8>> {
    let mut unique: SmallVec<[&[u8]; 24]> = SmallVec::with_capacity(spans.len());
    for &(start, end) in spans {
        let slice = &arena[start..end];
        if !unique.contains(&slice) {
            unique.push(slice);
        }
    }
    StateProof::encode_slices(key, &unique)
}

enum WalkResult {
    RootMissingOrMismatch,
    Value(Option<Vec<u8>>),
    Proof(Option<Vec<u8>>),
}

struct ProofNodeArena {
    stack: [u8; 2048],
    stack_len: usize,
    heap: Vec<u8>,
    spans: SmallVec<[(usize, usize); 24]>,
}

impl ProofNodeArena {
    #[inline]
    fn new() -> Self {
        Self {
            stack: [0u8; 2048],
            stack_len: 0,
            heap: Vec::new(),
            spans: SmallVec::new(),
        }
    }

    #[inline]
    fn push(&mut self, bytes: &[u8]) {
        if self.heap.is_empty() && self.stack_len + bytes.len() <= self.stack.len() {
            let start = self.stack_len;
            self.stack[start..start + bytes.len()].copy_from_slice(bytes);
            self.stack_len = start + bytes.len();
            self.spans.push((start, self.stack_len));
        } else {
            if self.heap.is_empty() && self.stack_len > 0 {
                self.heap.reserve((self.stack_len + bytes.len()).max(4096));
                self.heap.extend_from_slice(&self.stack[..self.stack_len]);
            }
            let start = self.heap.len();
            self.heap.extend_from_slice(bytes);
            self.spans.push((start, self.heap.len()));
        }
    }

    #[inline]
    fn encode(&self, key: &[u8]) -> MptResult<Vec<u8>> {
        let slice = if self.heap.is_empty() {
            &self.stack[..self.stack_len]
        } else {
            self.heap.as_slice()
        };
        encode_proof_arena(key, slice, &self.spans)
    }
}

fn walk_raw_path<S: MptStoreSnapshot>(
    store: &S,
    expected_root: UInt256,
    key: &[u8],
    collect_proof: bool,
) -> MptResult<WalkResult> {
    if expected_root.is_zero() {
        return Ok(WalkResult::RootMissingOrMismatch);
    }
    let mut nibbles_buf = MaybeUninit::<[u8; MAX_KEY_LENGTH]>::uninit();
    let mut rem = encode_nibbles(key, &mut nibbles_buf)?;

    // Stack-allocated `[0xf1, edges...]` key buffer (zero heap allocations).
    let mut path_key = [0u8; 1 + MAX_KEY_LENGTH + 4];
    path_key[0] = PATH_NODE_KEY_PREFIX;
    let mut path_len = 1usize;

    let mut expected_hash = expected_root;
    let verify_children = store.verify_path_node_hash_on_load();
    let mut arena = ProofNodeArena::new();

    for step_idx in 0..MAX_TRAVERSAL_STEPS {
        enum HopOutcome {
            RootMismatch,
            Found(Vec<u8>),
            NotFound,
            NextBranch {
                edge: u8,
                child_hash: UInt256,
                advance: usize,
            },
            NextExtension {
                edge: SmallVec<[u8; 64]>,
                child_hash: UInt256,
            },
        }

        let mut outcome: Option<MptResult<HopOutcome>> = None;
        let is_root = step_idx == 0;
        let found_in_store = store.with_bytes(&path_key[..path_len], &mut |raw| {
            let res = (|| -> MptResult<HopOutcome> {
                if raw.is_empty() {
                    return Err(MptError::invalid("stored path MPT node is empty"));
                }
                if is_root {
                    let first = NodeType::from_byte(raw[0]).map_err(|e| {
                        MptError::invalid(format!("invalid stored path MPT root type: {e}"))
                    })?;
                    if matches!(first, NodeType::HashNode | NodeType::Empty) {
                        return Err(MptError::invalid(
                            "stored path MPT root cannot be a hash or empty node",
                        ));
                    }
                    // Validate structural well-formedness first (matching `open_verified`),
                    // then verify exact root hash before walking children.
                    // PathTrie persists `[0xf1]` nodes with a trailing `reference = 1` varint.
                    let (body_len, step) = parse_raw_node(raw, rem, true)?;
                    let actual_hash = UInt256::from(Crypto::hash256(&raw[..body_len]));
                    if actual_hash != expected_hash {
                        return Ok(HopOutcome::RootMismatch);
                    }
                    if collect_proof {
                        arena.push(&raw[..body_len]);
                    }
                    return Ok(match step {
                        RawStep::FoundLeaf(v) => {
                            if collect_proof {
                                HopOutcome::Found(Vec::new())
                            } else {
                                HopOutcome::Found(v.to_vec())
                            }
                        }
                        RawStep::NotFound => HopOutcome::NotFound,
                        RawStep::NextBranch {
                            edge,
                            child_hash,
                            advance,
                        } => HopOutcome::NextBranch {
                            edge,
                            child_hash,
                            advance,
                        },
                        RawStep::NextExtension { edge, child_hash } => HopOutcome::NextExtension {
                            edge: SmallVec::from_slice(edge),
                            child_hash,
                        },
                    });
                }

                let (body_len, step) = parse_raw_node(raw, rem, true)?;
                if verify_children && !expected_hash.is_zero() {
                    let actual_hash = UInt256::from(Crypto::hash256(&raw[..body_len]));
                    if actual_hash != expected_hash {
                        return Err(MptError::invalid(format!(
                            "stored path MPT node hash mismatch: expected {expected_hash}, got {actual_hash}"
                        )));
                    }
                }
                if collect_proof {
                    arena.push(&raw[..body_len]);
                }
                Ok(match step {
                    RawStep::FoundLeaf(v) => {
                        if collect_proof {
                            HopOutcome::Found(Vec::new())
                        } else {
                            HopOutcome::Found(v.to_vec())
                        }
                    }
                    RawStep::NotFound => HopOutcome::NotFound,
                    RawStep::NextBranch {
                        edge,
                        child_hash,
                        advance,
                    } => HopOutcome::NextBranch {
                        edge,
                        child_hash,
                        advance,
                    },
                    RawStep::NextExtension { edge, child_hash } => HopOutcome::NextExtension {
                        edge: SmallVec::from_slice(edge),
                        child_hash,
                    },
                })
            })();
            outcome = Some(res);
        })?;

        if !found_in_store {
            if is_root {
                return Ok(WalkResult::RootMissingOrMismatch);
            }
            return Err(MptError::storage(format!(
                "path MPT node missing for hash {expected_hash}"
            )));
        }

        match outcome.expect("visitor called when found")? {
            HopOutcome::RootMismatch => return Ok(WalkResult::RootMissingOrMismatch),
            HopOutcome::Found(val) => {
                return if collect_proof {
                    Ok(WalkResult::Proof(Some(arena.encode(key)?)))
                } else {
                    Ok(WalkResult::Value(Some(val)))
                };
            }
            HopOutcome::NotFound => {
                return Ok(if collect_proof {
                    WalkResult::Proof(None)
                } else {
                    WalkResult::Value(None)
                });
            }
            HopOutcome::NextBranch {
                edge,
                child_hash,
                advance,
            } => {
                if path_len >= path_key.len() {
                    return Err(MptError::invalid("path MPT key buffer overflow"));
                }
                path_key[path_len] = edge;
                path_len += 1;
                rem = &rem[advance..];
                expected_hash = child_hash;
            }
            HopOutcome::NextExtension { edge, child_hash } => {
                if path_len + edge.len() > path_key.len() {
                    return Err(MptError::invalid("path MPT key buffer overflow"));
                }
                path_key[path_len..path_len + edge.len()].copy_from_slice(&edge);
                path_len += edge.len();
                rem = &rem[edge.len()..];
                expected_hash = child_hash;
            }
        }
    }

    Err(MptError::invalid("path MPT traversal step limit exceeded"))
}

fn walk_raw_hash<S: MptStoreSnapshot>(
    store: &S,
    root: UInt256,
    key: &[u8],
    collect_proof: bool,
) -> MptResult<WalkResult> {
    if root.is_zero() {
        return Ok(WalkResult::RootMissingOrMismatch);
    }
    let mut nibbles_buf = MaybeUninit::<[u8; MAX_KEY_LENGTH]>::uninit();
    let mut rem = encode_nibbles(key, &mut nibbles_buf)?;

    let mut current_hash = root;
    let mut arena = ProofNodeArena::new();

    for step_idx in 0..MAX_TRAVERSAL_STEPS {
        enum HopOutcome {
            Found(Vec<u8>),
            NotFound,
            Next { child_hash: UInt256, advance: usize },
        }

        let is_root = step_idx == 0;
        let mut outcome: Option<MptResult<HopOutcome>> = None;
        let found_in_store = store.with_node_bytes(NODE_KEY_PREFIX, &current_hash, &mut |raw| {
            let res = (|| -> MptResult<HopOutcome> {
                let (body_len, step) = parse_raw_node(raw, rem, true)?;
                if collect_proof {
                    arena.push(&raw[..body_len]);
                }
                Ok(match step {
                    RawStep::FoundLeaf(v) => {
                        if collect_proof {
                            HopOutcome::Found(Vec::new())
                        } else {
                            HopOutcome::Found(v.to_vec())
                        }
                    }
                    RawStep::NotFound => HopOutcome::NotFound,
                    RawStep::NextBranch {
                        child_hash,
                        advance,
                        ..
                    } => HopOutcome::Next {
                        child_hash,
                        advance,
                    },
                    RawStep::NextExtension { edge, child_hash } => HopOutcome::Next {
                        child_hash,
                        advance: edge.len(),
                    },
                })
            })();
            outcome = Some(res);
        })?;

        if !found_in_store {
            if is_root {
                return Ok(WalkResult::RootMissingOrMismatch);
            }
            return Err(MptError::storage(format!(
                "MPT node missing for hash {current_hash}"
            )));
        }

        match outcome.expect("visitor called when found")? {
            HopOutcome::Found(val) => {
                return if collect_proof {
                    Ok(WalkResult::Proof(Some(arena.encode(key)?)))
                } else {
                    Ok(WalkResult::Value(Some(val)))
                };
            }
            HopOutcome::NotFound => {
                return Ok(if collect_proof {
                    WalkResult::Proof(None)
                } else {
                    WalkResult::Value(None)
                });
            }
            HopOutcome::Next {
                child_hash,
                advance,
            } => {
                rem = &rem[advance..];
                current_hash = child_hash;
            }
        }
    }

    Err(MptError::invalid("MPT traversal step limit exceeded"))
}

/// Verifies that the persisted `[0xf1]` path-addressed trie root exists, is
/// structurally well-formed, and hashes to `expected_root` without walking children.
pub fn raw_path_root_matches<S: MptStoreSnapshot>(
    store: &S,
    expected_root: UInt256,
) -> MptResult<bool> {
    if expected_root.is_zero() {
        return Ok(false);
    }
    let root_key = [PATH_NODE_KEY_PREFIX];
    let mut outcome: Option<MptResult<bool>> = None;
    let found = store.with_bytes(&root_key, &mut |raw| {
        let res = (|| -> MptResult<bool> {
            if raw.is_empty() {
                return Err(MptError::invalid("stored path MPT node is empty"));
            }
            let first = NodeType::from_byte(raw[0]).map_err(|e| {
                MptError::invalid(format!("invalid stored path MPT root type: {e}"))
            })?;
            if matches!(first, NodeType::HashNode | NodeType::Empty) {
                return Err(MptError::invalid(
                    "stored path MPT root cannot be a hash or empty node",
                ));
            }
            let (body_len, _) = parse_raw_node(raw, &[], true)?;
            Ok(UInt256::from(Crypto::hash256(&raw[..body_len])) == expected_root)
        })();
        outcome = Some(res);
    })?;
    if !found {
        return Ok(false);
    }
    outcome.expect("visitor called when found")
}

/// Zero-`Node` lookup over a persisted `[0xf1]` path-addressed trie verified
/// against `expected_root`.
///
/// Returns `Ok(None)` when `[0xf1]` is absent or belongs to a different root,
/// `Ok(Some(None))` when the root matches and `key` is absent, or
/// `Ok(Some(Some(value)))` when found.
pub fn raw_path_get<S: MptStoreSnapshot>(
    store: &S,
    expected_root: UInt256,
    key: &[u8],
) -> MptResult<Option<Option<Vec<u8>>>> {
    match walk_raw_path(store, expected_root, key, false)? {
        WalkResult::RootMissingOrMismatch => Ok(None),
        WalkResult::Value(v) => Ok(Some(v)),
        WalkResult::Proof(_) => unreachable!(),
    }
}

/// Zero-`Node` wire-encoded StateService proof builder over a persisted `[0xf1]`
/// path-addressed trie verified against `expected_root`.
pub fn raw_path_proof_encoded<S: MptStoreSnapshot>(
    store: &S,
    expected_root: UInt256,
    key: &[u8],
) -> MptResult<Option<Option<Vec<u8>>>> {
    match walk_raw_path(store, expected_root, key, true)? {
        WalkResult::RootMissingOrMismatch => Ok(None),
        WalkResult::Proof(p) => Ok(Some(p)),
        WalkResult::Value(_) => unreachable!(),
    }
}

/// Zero-`Node` lookup over a persisted `[0xf0]` hash-addressed archive trie.
pub fn raw_hash_get<S: MptStoreSnapshot>(
    store: &S,
    root: UInt256,
    key: &[u8],
) -> MptResult<Option<Option<Vec<u8>>>> {
    match walk_raw_hash(store, root, key, false)? {
        WalkResult::RootMissingOrMismatch => Ok(None),
        WalkResult::Value(v) => Ok(Some(v)),
        WalkResult::Proof(_) => unreachable!(),
    }
}

/// Zero-`Node` wire-encoded StateService proof builder over a persisted `[0xf0]`
/// hash-addressed archive trie.
pub fn raw_hash_proof_encoded<S: MptStoreSnapshot>(
    store: &S,
    root: UInt256,
    key: &[u8],
) -> MptResult<Option<Option<Vec<u8>>>> {
    match walk_raw_hash(store, root, key, true)? {
        WalkResult::RootMissingOrMismatch => Ok(None),
        WalkResult::Proof(p) => Ok(Some(p)),
        WalkResult::Value(_) => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::MptStoreSnapshot;
    use crate::path_trie::PathTrie;
    use crate::trie::Trie;
    use parking_lot::RwLock;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[derive(Default)]
    struct MemStore(RwLock<HashMap<Vec<u8>, Vec<u8>>>);

    impl MptStoreSnapshot for MemStore {
        fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
            Ok(self.0.read().get(key).cloned())
        }

        fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> MptResult<bool> {
            let guard = self.0.read();
            if let Some(bytes) = guard.get(key) {
                visitor(bytes);
                Ok(true)
            } else {
                Ok(false)
            }
        }

        fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
            self.0.write().insert(key, value);
            Ok(())
        }

        fn delete(&self, key: Vec<u8>) -> MptResult<()> {
            self.0.write().remove(&key);
            Ok(())
        }
    }

    #[test]
    fn raw_path_and_hash_match_canonical_tries_byte_for_byte() {
        let entries: &[(&[u8], &[u8])] = &[
            (b"\x01", b"root_prefix_val"),
            (b"\x01\x02", b"branch_slot16_child"),
            (b"\x01\x02\x03\x04", b"deep_extension_val"),
            (b"\x01\x02\x03\x05", b"sibling_val"),
            (b"\xaa\xbb\xcc", b"other_subtree"),
            (b"\xaa\xbb\xcd\xee", b"other_deep"),
        ];

        let path_store = Arc::new(MemStore::default());
        let mut path_trie = PathTrie::new(Arc::clone(&path_store));
        for &(k, v) in entries {
            path_trie.put(k, v).unwrap();
        }
        path_trie.commit().unwrap();
        let path_root = path_trie.root_hash().unwrap();

        let hash_store = Arc::new(MemStore::default());
        let mut hash_trie = Trie::new(Arc::clone(&hash_store), None, true);
        for &(k, v) in entries {
            hash_trie.put(k, v).unwrap();
        }
        hash_trie.commit().unwrap();
        let hash_root = hash_trie.root_hash().unwrap();
        assert_eq!(path_root, hash_root);

        for &(k, v) in entries {
            assert_eq!(
                raw_path_get(path_store.as_ref(), path_root, k).unwrap(),
                Some(Some(v.to_vec()))
            );
            assert_eq!(
                raw_hash_get(hash_store.as_ref(), hash_root, k).unwrap(),
                Some(Some(v.to_vec()))
            );

            let canonical_path_proof = path_trie.try_get_proof_encoded(k).unwrap().unwrap();
            let canonical_hash_proof = hash_trie.try_get_proof_encoded(k).unwrap().unwrap();
            let fast_path_proof = raw_path_proof_encoded(path_store.as_ref(), path_root, k)
                .unwrap()
                .unwrap()
                .unwrap();
            let fast_hash_proof = raw_hash_proof_encoded(hash_store.as_ref(), hash_root, k)
                .unwrap()
                .unwrap()
                .unwrap();

            assert_eq!(fast_path_proof, canonical_path_proof);
            assert_eq!(fast_hash_proof, canonical_hash_proof);
            assert_eq!(fast_path_proof, fast_hash_proof);
            let decoded = StateProof::decode(&fast_path_proof).unwrap();
            let proof_set: std::collections::HashSet<Vec<u8>> = decoded.nodes.into_iter().collect();
            let verified = crate::verify_proof(path_root, &decoded.key, &proof_set).unwrap();
            assert_eq!(verified, v);
        }

        // Absent keys and mismatched roots.
        for absent in [
            b"\x01\x03".as_slice(),
            b"\xff".as_slice(),
            b"\x01\x02\x03".as_slice(),
        ] {
            assert_eq!(
                raw_path_get(path_store.as_ref(), path_root, absent).unwrap(),
                Some(None)
            );
            assert_eq!(
                raw_path_proof_encoded(path_store.as_ref(), path_root, absent).unwrap(),
                Some(None)
            );
            assert_eq!(
                raw_hash_get(hash_store.as_ref(), hash_root, absent).unwrap(),
                Some(None)
            );
            assert_eq!(
                raw_hash_proof_encoded(hash_store.as_ref(), hash_root, absent).unwrap(),
                Some(None)
            );
        }

        let bogus_root = UInt256::from([0x42u8; 32]);
        assert_eq!(
            raw_path_get(path_store.as_ref(), bogus_root, b"\x01").unwrap(),
            None
        );
        assert_eq!(
            raw_hash_get(hash_store.as_ref(), bogus_root, b"\x01").unwrap(),
            None
        );
    }
}
