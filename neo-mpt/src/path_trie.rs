#![allow(unsafe_code)]
//! Path-addressed (pruned) Merkle Patricia Trie (`full_state = false`).
//!
//! Unlike hash-addressed [`Trie`](super::Trie) (which persists nodes under
//! `[0xf0, node_hash(32)]` and maintains reference counts or archive history),
//! [`PathTrie`] persists every live node under its unique nibble path
//! `[PATH_NODE_KEY_PREFIX (0xf1), edge_0, edge_1, ...]` where:
//! - root sits at `[0xf1]`,
//! - branch nibble child `i ∈ 0..=15` sits at `parent_path || [i]`,
//! - branch value leaf (slot 16 / [`BRANCH_VALUE_INDEX`]) sits at `parent_path || [16]`,
//! - extension child sits at `parent_path || ext_key`.
//!
//! # Key properties
//! - **100% consensus & proof equivalence**: uses the exact same [`Node`]
//!   structure, hashing, and `to_array_without_reference()` wire format as
//!   hash-addressed `Trie` / Neo C# `MPTTrie`, so `root_hash()`, `get()`,
//!   `find_limited()`, and `try_get_proof()` / `verify_proof()` are byte-for-byte
//!   identical.
//! - **Zero reference-counting overhead**: updating a leaf overwrites its path
//!   and ancestor branch/extension nodes in place at the exact same physical
//!   keys with zero reference-count reads or orphan hash bloat.
//! - **Lexicographic locality**: sibling and contract-scoped trie nodes share
//!   their physical key prefix, keeping B+Tree (`MDBX`) reads and writes
//!   tightly clustered.

use super::cache::{GlobalNodeCache, MptEncodedPathNodes, MptScratch, MptStoreSnapshot};
use super::error::{MptError, MptResult};
use super::node::{BRANCH_CHILD_COUNT, BRANCH_VALUE_INDEX, MAX_KEY_LENGTH, MAX_VALUE_LENGTH, Node};
use super::node_type::NodeType;
use super::profile::{MptProfile, MptProfileStage, MptProfileTimer};
use super::trie::{Trie, TrieEntry};
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use neo_primitives::codec::serializable::helper::get_var_size_bytes;
use neo_primitives::codec::var_int::write_var_int;
use neo_primitives::codec::{MemoryReader, Serializable};
use smallvec::SmallVec;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

/// Key prefix byte separating path-addressed trie nodes from hash-addressed
/// nodes ([`super::NODE_KEY_PREFIX`] = `0xf0`).
pub const PATH_NODE_KEY_PREFIX: u8 = 0xf1;

/// Sentinel edge byte for a branch node's embedded value leaf (`slot 16`).
pub const PATH_VALUE_SLOT_SENTINEL: u8 = BRANCH_VALUE_INDEX as u8;

const MAX_MPT_DEPTH: usize = MAX_KEY_LENGTH * 2 + 4;

type NibblePathBuf = SmallVec<[u8; 64]>;

/// Encodes a trie node's edge path into its physical store key `[0xf1, edges...]`.
#[inline]
#[must_use]
pub fn path_node_key(path: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + path.len());
    key.push(PATH_NODE_KEY_PREFIX);
    key.extend_from_slice(path);
    key
}

#[inline]
fn with_path_node_key<R>(path: &[u8], f: impl FnOnce(&[u8]) -> R) -> R {
    let mut stack = [0u8; MAX_KEY_LENGTH + 4];
    let total = 1 + path.len();
    if total <= stack.len() {
        stack[0] = PATH_NODE_KEY_PREFIX;
        stack[1..total].copy_from_slice(path);
        f(&stack[..total])
    } else {
        let key = path_node_key(path);
        f(&key)
    }
}

/// Zero-cost wrapper enforcing `PathTrie::verify_on_load` at every recursive
/// `resolve_at` call without threading extra arguments across recursion frames.
struct VerifyGate<'a, S>(&'a S, bool);

enum LeafVal<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

impl LeafVal<'_> {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Owned(bytes) => bytes.as_slice(),
        }
    }

    #[inline]
    fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Borrowed(bytes) => bytes.to_vec(),
            Self::Owned(bytes) => bytes,
        }
    }
}

enum DeleteSink<'a> {
    Direct(&'a mut HashSet<Vec<u8>>),
    #[cfg(feature = "parallel")]
    Deferred {
        lookup: &'a HashSet<Vec<u8>>,
        cancelled: &'a mut Vec<Vec<u8>>,
    },
}

impl DeleteSink<'_> {
    #[inline]
    fn cancel(&mut self, path: &[u8]) {
        match self {
            Self::Direct(set) => {
                if !set.is_empty() {
                    set.remove(path);
                }
            }
            #[cfg(feature = "parallel")]
            Self::Deferred { lookup, cancelled } => {
                if lookup.contains(path) {
                    cancelled.push(path.to_vec());
                }
            }
        }
    }
}

impl<S: MptStoreSnapshot> MptStoreSnapshot for VerifyGate<'_, S> {
    #[inline]
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        self.0.try_get(key)
    }

    #[inline]
    fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> MptResult<bool> {
        self.0.with_bytes(key, visitor)
    }

    #[inline]
    fn with_node_bytes(
        &self,
        prefix: u8,
        hash: &UInt256,
        visitor: &mut dyn FnMut(&[u8]),
    ) -> MptResult<bool> {
        self.0.with_node_bytes(prefix, hash, visitor)
    }

    #[inline]
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.0.put(key, value)
    }

    #[inline]
    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.0.delete(key)
    }

    #[inline]
    fn verify_path_node_hash_on_load(&self) -> bool {
        self.1 && self.0.verify_path_node_hash_on_load()
    }
}

/// Pruned path-addressed Merkle Patricia Trie backed by an [`MptStoreSnapshot`].
pub struct PathTrie<S>
where
    S: MptStoreSnapshot,
{
    store: Arc<S>,
    root: Node,
    node_cache: Option<Arc<GlobalNodeCache>>,
    pending_deletes: HashSet<Vec<u8>>,
    encoded_writes: MptEncodedPathNodes,
    profile: Option<Arc<MptProfile>>,
    verify_on_load: bool,
}

impl<S> std::fmt::Debug for PathTrie<S>
where
    S: MptStoreSnapshot,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PathTrie")
            .field("root_type", &self.root.node_type)
            .field("pending_deletes", &self.pending_deletes.len())
            .finish_non_exhaustive()
    }
}

impl<S> PathTrie<S>
where
    S: MptStoreSnapshot,
{
    /// Creates an empty path-addressed trie over `store`.
    #[must_use]
    pub fn new(store: Arc<S>) -> Self {
        Self {
            store,
            root: Node::new(),
            node_cache: None,
            pending_deletes: HashSet::new(),
            encoded_writes: MptEncodedPathNodes::new(),
            profile: None,
            verify_on_load: true,
        }
    }

    /// Creates a path-addressed trie starting from an existing in-memory `root`
    /// node (e.g. a warm root retained across blocks or a `HashNode` stub).
    #[must_use]
    pub fn from_root_node(store: Arc<S>, root: Node) -> Self {
        Self {
            store,
            root,
            node_cache: None,
            pending_deletes: HashSet::new(),
            encoded_writes: MptEncodedPathNodes::new(),
            profile: None,
            verify_on_load: true,
        }
    }

    /// Creates a path-addressed trie starting from an existing in-memory `root`
    /// node while reusing scratch buffers from `scratch` across consecutive commits.
    #[must_use]
    pub fn from_root_node_and_scratch(store: Arc<S>, root: Node, scratch: &mut MptScratch) -> Self {
        let mut pending_deletes = std::mem::take(&mut scratch.path_pending_deletes);
        pending_deletes.clear();
        let mut encoded_writes = std::mem::take(&mut scratch.path_encoded_writes);
        encoded_writes.clear();
        Self {
            store,
            root,
            node_cache: None,
            pending_deletes,
            encoded_writes,
            profile: None,
            verify_on_load: true,
        }
    }

    /// Consumes this trie, returning its in-memory root [`Node`] while recycling
    /// its scratch allocations into `scratch`.
    #[inline]
    pub fn into_root_and_scratch(mut self, scratch: &mut MptScratch) -> Node {
        self.pending_deletes.clear();
        self.encoded_writes.clear();
        scratch.path_pending_deletes = self.pending_deletes;
        scratch.path_encoded_writes = self.encoded_writes;
        self.root
    }

    /// Flushes all dirty `[0xf1, path...]` nodes and deletions by invoking
    /// `on_entry(full_key, None)` for deletes followed by `on_entry(full_key, Some(encoded_val))`
    /// for puts with stack-assembled keys (`key_prefix || [0xf1, path...]`),
    /// eliminating per-node `Vec<u8>` heap allocations.
    pub fn flush_dirty_with(
        &mut self,
        key_prefix: &[u8],
        mut on_entry: impl FnMut(&[u8], Option<&[u8]>),
    ) -> MptResult<UInt256> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Commit);
        self.encoded_writes.clear();
        let mut cur_path = NibblePathBuf::new();
        let root_hash = if self.root.is_empty() {
            UInt256::zero()
        } else if self.root.is_dirty() {
            let _hash_timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Hash);
            Self::flush_dirty_node(
                &mut self.root,
                &mut cur_path,
                &mut DeleteSink::Direct(&mut self.pending_deletes),
                self.profile.as_deref(),
                &mut self.encoded_writes,
                true,
            )?
        } else {
            self.root.hash()
        };

        let mut stack_key = [0u8; 128];
        let mut heap_key = Vec::new();
        for path in self.pending_deletes.drain() {
            let total = key_prefix.len() + 1 + path.len();
            if total <= stack_key.len() {
                stack_key[..key_prefix.len()].copy_from_slice(key_prefix);
                stack_key[key_prefix.len()] = PATH_NODE_KEY_PREFIX;
                stack_key[key_prefix.len() + 1..total].copy_from_slice(&path);
                on_entry(&stack_key[..total], None);
            } else {
                heap_key.clear();
                heap_key.reserve(total);
                heap_key.extend_from_slice(key_prefix);
                heap_key.push(PATH_NODE_KEY_PREFIX);
                heap_key.extend_from_slice(&path);
                on_entry(&heap_key, None);
            }
        }
        for (mpt_key, encoded_val) in self.encoded_writes.iter() {
            let total = key_prefix.len() + mpt_key.len();
            if total <= stack_key.len() {
                stack_key[..key_prefix.len()].copy_from_slice(key_prefix);
                stack_key[key_prefix.len()..total].copy_from_slice(mpt_key);
                on_entry(&stack_key[..total], Some(encoded_val));
            } else {
                heap_key.clear();
                heap_key.reserve(total);
                heap_key.extend_from_slice(key_prefix);
                heap_key.extend_from_slice(mpt_key);
                on_entry(&heap_key, Some(encoded_val));
            }
        }
        self.encoded_writes.clear();
        Ok(root_hash)
    }

    /// Flushes all dirty `[0xf1, path...]` nodes and deletions directly into
    /// caller-owned raw store entry buffers prefixed by `key_prefix` (e.g.
    /// `[STATE_ROOT_STORAGE_ID(4), PREFIX_TRIE_NODE(1)]`), bypassing store
    /// snapshot staging and `StorageKey`/`StorageItem` boxing.
    pub fn flush_dirty_into_raw_entries(
        &mut self,
        key_prefix: &[u8],
        entries_out: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) -> MptResult<UInt256> {
        self.flush_dirty_with(key_prefix, |key, val| {
            entries_out.push((key.to_vec(), val.map(<[u8]>::to_vec)));
        })
    }

    /// Attaches an optional bounded compact-node cache used when resolving
    /// collapsed `HashNode` stubs back into memory.
    #[must_use]
    pub fn with_node_cache(mut self, node_cache: Option<Arc<GlobalNodeCache>>) -> Self {
        self.node_cache = node_cache;
        self
    }

    /// Configures whether cold node reads verify `node.try_hash() == expected_hash`.
    /// Disable only for trusted local storage (e.g. MDBX); keep enabled for P2P proofs.
    #[must_use]
    pub const fn with_verify_on_load(mut self, verify_on_load: bool) -> Self {
        self.verify_on_load = verify_on_load;
        self
    }

    /// Opens the persisted path-addressed trie at `[0xf1]` and verifies that
    /// its cryptographic root hash matches `expected_root`.
    ///
    /// Returns `Ok(None)` when `expected_root` is zero, when the store has no
    /// path-addressed root, or when the stored root belongs to a different
    /// height (pruned historical root).
    pub fn open_verified(store: Arc<S>, expected_root: UInt256) -> MptResult<Option<Self>> {
        if expected_root.is_zero() {
            return Ok(None);
        }
        let mut parsed: Option<MptResult<Node>> = None;
        let found = with_path_node_key(&[], |k| {
            store.with_bytes(k, &mut |bytes| {
                let mut reader = MemoryReader::new(bytes);
                parsed = Some((|| {
                    let node = Node::deserialize(&mut reader).map_err(MptError::from)?;
                    if reader.position() != bytes.len() {
                        return Err(MptError::invalid(
                            "stored path MPT root contains trailing bytes",
                        ));
                    }
                    Ok(node)
                })());
            })
        })?;
        if !found {
            return Ok(None);
        }
        let mut node = parsed.expect("visitor ran when found")?;
        if matches!(node.node_type, NodeType::HashNode | NodeType::Empty) {
            return Err(MptError::invalid(
                "stored path MPT root cannot be a hash or empty node",
            ));
        }
        let actual_hash = node.try_hash()?;
        if actual_hash != expected_root {
            return Ok(None);
        }
        node.clear_dirty();
        node.set_cached_hash_mut(expected_root);
        Ok(Some(Self::from_root_node(store, node)))
    }

    /// Attaches an observation-only profiler to this trie.
    #[must_use]
    pub fn with_profile(mut self, profile: Arc<MptProfile>) -> Self {
        self.profile = Some(profile);
        self
    }

    /// Returns a reference to the current root node.
    #[inline]
    #[must_use]
    pub const fn root(&self) -> &Node {
        &self.root
    }

    /// Consumes this trie and returns its in-memory root [`Node`].
    #[inline]
    #[must_use]
    pub fn into_root(self) -> Node {
        self.root
    }

    /// Collapses resolved subtrees deeper than `max_depth` into `HashNode` stubs
    /// to bound in-memory footprint across long syncs.
    pub fn dehydrate_beyond_depth(&mut self, max_depth: usize) {
        self.root.dehydrate_beyond_depth(max_depth);
    }

    /// Returns the current canonical MPT root hash, or `None` when empty.
    pub fn root_hash(&self) -> Option<UInt256> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::RootHash);
        if self.root.is_empty() {
            None
        } else {
            if self.root.is_dirty() {
                let _ = Trie::<S>::serial_hash_subtrees(&self.root, self.profile.as_deref());
            }
            Some(self.root.hash())
        }
    }

    /// Inserts or updates `key -> value`.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> MptResult<()> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Update);
        let mut nibbles_buf = [0u8; MAX_KEY_LENGTH];
        let rem = encode_lookup_key_into(key, &mut nibbles_buf)?;
        ensure_value_length(value)?;
        let mut cur_path = NibblePathBuf::new();
        let gate = VerifyGate(self.store.as_ref(), self.verify_on_load);
        Self::put_at(
            &gate,
            self.node_cache.as_deref(),
            self.profile.as_deref(),
            &mut self.root,
            &mut cur_path,
            rem,
            LeafVal::Borrowed(value),
            0,
        )
    }

    /// Inserts or updates `key -> value`, moving `value` directly into the leaf node.
    pub fn put_owned(&mut self, key: &[u8], value: Vec<u8>) -> MptResult<()> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Update);
        let mut nibbles_buf = [0u8; MAX_KEY_LENGTH];
        let rem = encode_lookup_key_into(key, &mut nibbles_buf)?;
        ensure_value_length(&value)?;
        let mut cur_path = NibblePathBuf::new();
        let gate = VerifyGate(self.store.as_ref(), self.verify_on_load);
        Self::put_at(
            &gate,
            self.node_cache.as_deref(),
            self.profile.as_deref(),
            &mut self.root,
            &mut cur_path,
            rem,
            LeafVal::Owned(value),
            0,
        )
    }

    /// Deletes `key`, returning `true` if the key existed.
    pub fn delete(&mut self, key: &[u8]) -> MptResult<bool> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Update);
        let mut nibbles_buf = [0u8; MAX_KEY_LENGTH];
        let rem = encode_lookup_key_into(key, &mut nibbles_buf)?;
        let mut cur_path = NibblePathBuf::new();
        let gate = VerifyGate(self.store.as_ref(), self.verify_on_load);
        Self::delete_at(
            &gate,
            self.node_cache.as_deref(),
            &mut self.pending_deletes,
            self.profile.as_deref(),
            &mut self.root,
            &mut cur_path,
            rem,
            0,
        )
    }

    /// Applies a batch of `(key, Option<value>)` updates in sequence.
    pub fn apply_batch(&mut self, changes: &[(Vec<u8>, Option<Vec<u8>>)]) -> MptResult<()> {
        for (key, value) in changes {
            match value {
                Some(v) => self.put(key, v)?,
                None => {
                    let _ = self.delete(key)?;
                }
            }
        }
        Ok(())
    }

    /// Drains an owned batch of `(key, Option<value>)` updates without cloning leaf values.
    pub fn apply_owned_batch_draining(
        &mut self,
        changes: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
    ) -> MptResult<()> {
        for (key, value) in changes.drain(..) {
            match value {
                Some(v) => self.put_owned(&key, v)?,
                None => {
                    let _ = self.delete(&key)?;
                }
            }
        }
        Ok(())
    }

    /// Recomputes dirty subtree hashes in memory (optionally parallelized when
    /// dirty node count warrants Rayon wakeup) without serializing or persisting
    /// `[0xf1]` nodes yet.
    pub fn rehash_in_memory(&mut self) -> MptResult<UInt256> {
        self.rehash_in_memory_with_parallelism(true)
    }

    /// Variant of [`Self::rehash_in_memory`] with explicit control over parallel hashing.
    pub fn rehash_in_memory_with_parallelism(&mut self, parallel: bool) -> MptResult<UInt256> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::RootHash);
        if self.root.is_empty() {
            return Ok(UInt256::zero());
        }
        if self.root.is_dirty() {
            if parallel {
                Trie::<S>::parallel_hash_subtrees(&self.root, self.profile.as_deref())?;
            } else {
                Trie::<S>::serial_hash_subtrees(&self.root, self.profile.as_deref())?;
            }
        }
        Ok(self.root.hash())
    }

    /// Flushes all dirty nodes in place to `[0xf1, path...]` and removes any
    /// orphaned/collapsed paths from the underlying store.
    pub fn commit(&mut self) -> MptResult<()> {
        self.flush_dirty_nodes()
    }

    /// Flushes all accumulated dirty `[0xf1, path...]` nodes and deletions to the
    /// underlying store once.
    pub fn flush_dirty_nodes(&mut self) -> MptResult<()> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Commit);
        self.encoded_writes.clear();
        let mut cur_path = NibblePathBuf::new();
        if self.root.is_dirty() {
            let _hash_timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Hash);
            let _ = Self::flush_dirty_node(
                &mut self.root,
                &mut cur_path,
                &mut DeleteSink::Direct(&mut self.pending_deletes),
                self.profile.as_deref(),
                &mut self.encoded_writes,
                true,
            )?;
        }

        // Delete paths that were removed/collapsed and NOT recreated in this commit.
        if !self.pending_deletes.is_empty() {
            let _write_timer =
                MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::NodeWrite);
            for path in self.pending_deletes.drain() {
                self.store.delete(path_node_key(&path))?;
            }
        }

        if !self.encoded_writes.is_empty() {
            let _write_timer =
                MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::NodeWrite);
            let res = self.store.put_path_nodes_encoded(&self.encoded_writes);
            self.encoded_writes.clear();
            res?;
        }

        Ok(())
    }

    /// Retrieves the value associated with `key`, if present.
    pub fn get(&mut self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        let mut nibbles_buf = [0u8; MAX_KEY_LENGTH];
        let mut rem = encode_lookup_key_into(key, &mut nibbles_buf)?;
        let mut cur_path = NibblePathBuf::new();
        let mut node = &mut self.root;
        let mut steps = 0usize;

        loop {
            steps += 1;
            if steps > MAX_MPT_DEPTH {
                return Err(MptError::invalid("path MPT lookup step limit exceeded"));
            }
            match node.node_type {
                NodeType::LeafNode => {
                    return Ok(rem.is_empty().then(|| node.value().to_vec()));
                }
                NodeType::Empty => return Ok(None),
                NodeType::HashNode => {
                    let gate = VerifyGate(self.store.as_ref(), self.verify_on_load);
                    let resolved = Self::resolve_at(
                        &gate,
                        self.node_cache.as_deref(),
                        self.profile.as_deref(),
                        &cur_path,
                        node.hash(),
                    )?;
                    *node = resolved;
                }
                NodeType::BranchNode => {
                    let index = if rem.is_empty() {
                        BRANCH_VALUE_INDEX
                    } else {
                        let idx = rem[0] as usize;
                        rem = &rem[1..];
                        idx
                    };
                    if node.child(index).is_none() {
                        return Ok(None);
                    }
                    cur_path.push(index as u8);
                    node = node
                        .get_child_mut(index)
                        .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                }
                NodeType::ExtensionNode => {
                    let ext_key = node.key();
                    if rem.starts_with(ext_key) {
                        cur_path.extend_from_slice(ext_key);
                        rem = &rem[ext_key.len()..];
                        node = node
                            .get_next_mut()
                            .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    } else {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// Builds a canonical Neo N3 Merkle proof for `key` (byte-identical to
    /// [`Trie::try_get_proof`] and verifiable by [`super::verify_proof`]).
    pub fn try_get_proof(&mut self, key: &[u8]) -> MptResult<Option<HashSet<Vec<u8>>>> {
        let Some(nodes) = self.collect_proof_nodes(key)? else {
            return Ok(None);
        };
        Ok(Some(nodes.into_iter().collect()))
    }

    /// Builds a deduplicated StateService wire-encoded Merkle proof for `key`
    /// directly without building an intermediate `HashSet<Vec<u8>>`.
    pub fn try_get_proof_encoded(&mut self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        let Some(nodes) = self.collect_proof_nodes(key)? else {
            return Ok(None);
        };
        let mut unique: smallvec::SmallVec<[&[u8]; 24]> =
            smallvec::SmallVec::with_capacity(nodes.len());
        for node in &nodes {
            let slice = node.as_slice();
            if !unique.contains(&slice) {
                unique.push(slice);
            }
        }
        Ok(Some(crate::StateProof::encode_slices(key, &unique)?))
    }

    fn collect_proof_nodes(&mut self, key: &[u8]) -> MptResult<Option<Vec<Vec<u8>>>> {
        let mut nibbles_buf = [0u8; MAX_KEY_LENGTH];
        let mut rem = encode_lookup_key_into(key, &mut nibbles_buf)?;
        let mut cur_path = NibblePathBuf::new();
        let mut node = &mut self.root;
        let mut proof_nodes = Vec::with_capacity(16);
        let mut steps = 0usize;

        loop {
            steps += 1;
            if steps > MAX_MPT_DEPTH {
                return Err(MptError::invalid("path MPT proof step limit exceeded"));
            }
            match node.node_type {
                NodeType::LeafNode => {
                    if rem.is_empty() {
                        proof_nodes.push(node.to_array_without_reference()?);
                        return Ok(Some(proof_nodes));
                    }
                    return Ok(None);
                }
                NodeType::Empty => return Ok(None),
                NodeType::HashNode => {
                    let gate = VerifyGate(self.store.as_ref(), self.verify_on_load);
                    let resolved = Self::resolve_at(
                        &gate,
                        self.node_cache.as_deref(),
                        self.profile.as_deref(),
                        &cur_path,
                        node.hash(),
                    )?;
                    *node = resolved;
                }
                NodeType::BranchNode => {
                    proof_nodes.push(node.to_array_without_reference()?);
                    let index = if rem.is_empty() {
                        BRANCH_VALUE_INDEX
                    } else {
                        let idx = rem[0] as usize;
                        rem = &rem[1..];
                        idx
                    };
                    if node.child(index).is_none() {
                        return Ok(None);
                    }
                    cur_path.push(index as u8);
                    node = node
                        .get_child_mut(index)
                        .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                }
                NodeType::ExtensionNode => {
                    let ext_key = node.key();
                    if rem.starts_with(ext_key) {
                        proof_nodes.push(node.to_array_without_reference()?);
                        cur_path.extend_from_slice(ext_key);
                        rem = &rem[ext_key.len()..];
                        node = node
                            .get_next_mut()
                            .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    } else {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// Enumerates key/value pairs under `prefix`, optionally resuming strictly after `from`.
    pub fn find(&mut self, prefix: &[u8], from: Option<&[u8]>) -> MptResult<Vec<TrieEntry>> {
        self.find_limited(prefix, from, None)
    }

    /// Enumerates up to `max_results` key/value pairs under `prefix`, optionally
    /// resuming strictly after `from` (matching [`Trie::find_limited`]).
    pub fn find_limited(
        &mut self,
        prefix: &[u8],
        from: Option<&[u8]>,
        max_results: Option<usize>,
    ) -> MptResult<Vec<TrieEntry>> {
        if let Some(0) = max_results {
            return Ok(Vec::new());
        }
        if let Some(from_bytes) = from
            && !from_bytes.starts_with(prefix)
        {
            return Err(MptError::invalid(
                "`from` parameter must start with the supplied prefix",
            ));
        }
        let path = to_nibbles_checked(prefix)?;
        let from_path = from.map(to_nibbles_checked).transpose()?;

        let mut cur_path = NibblePathBuf::new();
        let gate = VerifyGate(self.store.as_ref(), self.verify_on_load);
        let (resolved_path, start) = Self::seek_node(
            &gate,
            self.node_cache.as_deref(),
            self.profile.as_deref(),
            &mut self.root,
            &mut cur_path,
            &path,
            0,
        )?;
        let Some((start_node, start_store_path)) = start else {
            return Ok(Vec::new());
        };

        let mut offset = 0usize;
        if let Some(ref from_vec) = from_path
            && !from_vec.is_empty()
        {
            let limit = resolved_path.len().min(from_vec.len());
            for i in 0..limit {
                if resolved_path[i] < from_vec[i] {
                    return Ok(Vec::new());
                }
                if resolved_path[i] > from_vec[i] {
                    offset = from_vec.len();
                    break;
                }
            }
            if offset == 0 {
                offset = resolved_path.len().min(from_vec.len());
            }
        }

        let mut results = Vec::new();
        let mut store_path = start_store_path;
        let mut key_nibbles = resolved_path;
        Self::traverse(
            &gate,
            self.node_cache.as_deref(),
            self.profile.as_deref(),
            &start_node,
            &mut key_nibbles,
            &mut store_path,
            from_path.as_deref().unwrap_or(&[]),
            offset,
            max_results,
            &mut results,
            0,
        )?;
        Ok(results)
    }

    fn resolve_at<T: MptStoreSnapshot>(
        store: &T,
        node_cache: Option<&GlobalNodeCache>,
        profile: Option<&MptProfile>,
        cur_path: &[u8],
        expected_hash: UInt256,
    ) -> MptResult<Node> {
        if let Some(cache) = node_cache
            && !expected_hash.is_zero()
        {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::NodeCache);
            if let Some(cached) = cache.get(&expected_hash) {
                return Ok((*cached).clone());
            }
        }
        let mut parsed: Option<MptResult<Node>> = None;
        let found = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::NodeRead);
            with_path_node_key(cur_path, |k| {
                store.with_bytes(k, &mut |bytes| {
                    let _deser = MptProfileTimer::new(profile, MptProfileStage::NodeDeserialize);
                    let mut reader = MemoryReader::new(bytes);
                    parsed = Some((|| {
                        let node = Node::deserialize(&mut reader).map_err(MptError::from)?;
                        if reader.position() != bytes.len() {
                            return Err(MptError::invalid(
                                "stored path MPT node contains trailing bytes",
                            ));
                        }
                        Ok(node)
                    })());
                })
            })?
        };
        if !found {
            return Err(MptError::storage("unable to resolve path MPT node"));
        }
        let mut node = parsed.expect("visitor ran when found")?;
        if matches!(node.node_type, NodeType::HashNode | NodeType::Empty) {
            return Err(MptError::invalid(
                "stored path MPT node cannot be a hash or empty node",
            ));
        }
        if store.verify_path_node_hash_on_load() {
            let actual = node.try_hash()?;
            if actual != expected_hash {
                return Err(MptError::invalid(format!(
                    "path MPT hash mismatch at path {cur_path:?}: expected {expected_hash}, got {actual}"
                )));
            }
        }
        node.clear_dirty();
        node.set_cached_hash_mut(expected_hash);
        if let Some(cache) = node_cache
            && !expected_hash.is_zero()
        {
            cache.put(expected_hash, Arc::new(node.to_cached_node(expected_hash)));
        }
        Ok(node)
    }

    #[allow(clippy::too_many_arguments)]
    fn put_at<T: MptStoreSnapshot>(
        store: &T,
        node_cache: Option<&GlobalNodeCache>,
        profile: Option<&MptProfile>,
        node: &mut Node,
        cur_path: &mut NibblePathBuf,
        rem: &[u8],
        value: LeafVal<'_>,
        depth: usize,
    ) -> MptResult<()> {
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("path MPT put depth limit exceeded"));
        }
        match node.node_type {
            NodeType::Empty => {
                let leaf = Node::new_leaf(value.into_vec());
                *node = if rem.is_empty() {
                    leaf
                } else {
                    Node::new_extension_from_slice(rem, leaf)?
                };
                Ok(())
            }
            NodeType::HashNode => {
                let resolved = Self::resolve_at(store, node_cache, profile, cur_path, node.hash())?;
                *node = resolved;
                Self::put_at(
                    store,
                    node_cache,
                    profile,
                    node,
                    cur_path,
                    rem,
                    value,
                    depth + 1,
                )
            }
            NodeType::LeafNode => {
                if rem.is_empty() {
                    if node.value() != value.as_slice() {
                        match value {
                            LeafVal::Borrowed(bytes) => node.overwrite_leaf_value_in_place(bytes),
                            LeafVal::Owned(bytes) => node.overwrite_leaf_value_owned(bytes),
                        }
                    }
                    return Ok(());
                }
                // Split leaf into a branch at `cur_path`: the existing leaf
                // relocates from `cur_path` to `cur_path || [16]`, so it MUST
                // be marked dirty to persist at its new slot-16 path.
                let mut old_leaf = std::mem::take(node);
                old_leaf.set_dirty();

                let mut branch = Node::new_branch();
                branch.set_child(BRANCH_VALUE_INDEX, old_leaf);
                let new_leaf = Node::new_leaf(value.into_vec());
                let new_child = if rem.len() == 1 {
                    new_leaf
                } else {
                    Node::new_extension_from_slice(&rem[1..], new_leaf)?
                };
                branch.set_child(rem[0] as usize, new_child);
                *node = branch;
                Ok(())
            }
            NodeType::ExtensionNode => {
                let common = common_prefix_len(node.key(), rem);
                if common == node.key().len() {
                    let prev_len = cur_path.len();
                    cur_path.extend_from_slice(node.key());
                    let next = node
                        .get_next_mut()
                        .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    let res = Self::put_at(
                        store,
                        node_cache,
                        profile,
                        next,
                        cur_path,
                        &rem[common..],
                        value,
                        depth + 1,
                    );
                    cur_path.truncate(prev_len);
                    res?;
                    if node.next().is_some_and(|n| n.is_dirty()) {
                        node.set_dirty();
                    }
                    return Ok(());
                }

                // Split extension at `common`. Note that `old_next_arc` remains
                // at its exact original physical path `cur_path || old_key`.
                let old_key = node.take_key_inline();
                let old_next_arc = node
                    .take_next_arc()
                    .ok_or_else(|| MptError::invalid("extension node missing child"))?;

                let mut branch = Node::new_branch();
                let old_slot = old_key[common] as usize;
                if common + 1 == old_key.len() {
                    branch.set_child_arc(old_slot, old_next_arc);
                } else {
                    let suffix_ext =
                        Node::new_extension_with_arc(&old_key[common + 1..], old_next_arc)?;
                    branch.set_child(old_slot, suffix_ext);
                }

                let new_leaf = Node::new_leaf(value.into_vec());
                if common == rem.len() {
                    branch.set_child(BRANCH_VALUE_INDEX, new_leaf);
                } else {
                    let new_slot = rem[common] as usize;
                    let new_child = if common + 1 == rem.len() {
                        new_leaf
                    } else {
                        Node::new_extension_from_slice(&rem[common + 1..], new_leaf)?
                    };
                    branch.set_child(new_slot, new_child);
                }

                *node = if common == 0 {
                    branch
                } else {
                    Node::new_extension_from_slice(&old_key[..common], branch)?
                };
                Ok(())
            }
            NodeType::BranchNode => {
                let (index, sub_rem) = if rem.is_empty() {
                    (BRANCH_VALUE_INDEX, rem)
                } else {
                    (rem[0] as usize, &rem[1..])
                };
                if node.child(index).is_none() {
                    if depth + 1 > MAX_MPT_DEPTH {
                        return Err(MptError::invalid("path MPT put depth limit exceeded"));
                    }
                    let new_leaf = Node::new_leaf(value.into_vec());
                    let new_child = if sub_rem.is_empty() {
                        new_leaf
                    } else {
                        Node::new_extension_from_slice(sub_rem, new_leaf)?
                    };
                    node.set_child(index, new_child);
                    return Ok(());
                }
                cur_path.push(index as u8);
                let child = node
                    .get_child_mut(index)
                    .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                let res = Self::put_at(
                    store,
                    node_cache,
                    profile,
                    child,
                    cur_path,
                    sub_rem,
                    value,
                    depth + 1,
                );
                cur_path.pop();
                res?;
                if node.child(index).is_some_and(|c| c.is_dirty()) {
                    node.set_dirty();
                }
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn delete_at<T: MptStoreSnapshot>(
        store: &T,
        node_cache: Option<&GlobalNodeCache>,
        pending_deletes: &mut HashSet<Vec<u8>>,
        profile: Option<&MptProfile>,
        node: &mut Node,
        cur_path: &mut NibblePathBuf,
        rem: &[u8],
        depth: usize,
    ) -> MptResult<bool> {
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("path MPT delete depth limit exceeded"));
        }
        match node.node_type {
            NodeType::Empty => Ok(false),
            NodeType::HashNode => {
                let resolved = Self::resolve_at(store, node_cache, profile, cur_path, node.hash())?;
                *node = resolved;
                Self::delete_at(
                    store,
                    node_cache,
                    pending_deletes,
                    profile,
                    node,
                    cur_path,
                    rem,
                    depth + 1,
                )
            }
            NodeType::LeafNode => {
                if rem.is_empty() {
                    pending_deletes.insert(cur_path.to_vec());
                    *node = Node::new();
                    return Ok(true);
                }
                Ok(false)
            }
            NodeType::ExtensionNode => {
                if !rem.starts_with(node.key()) {
                    return Ok(false);
                }
                let consumed = node.key().len();
                let prev_len = cur_path.len();
                cur_path.extend_from_slice(node.key());
                let deleted = {
                    let next = node
                        .get_next_mut()
                        .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    Self::delete_at(
                        store,
                        node_cache,
                        pending_deletes,
                        profile,
                        next,
                        cur_path,
                        &rem[consumed..],
                        depth + 1,
                    )
                };
                let deleted = match deleted {
                    Ok(v) => v,
                    Err(e) => {
                        cur_path.truncate(prev_len);
                        return Err(e);
                    }
                };
                if !deleted {
                    cur_path.truncate(prev_len);
                    return Ok(false);
                }

                let next_is_empty = node.next().is_none_or(|n| n.is_empty());
                if next_is_empty {
                    cur_path.truncate(prev_len);
                    pending_deletes.insert(cur_path.to_vec());
                    *node = Node::new();
                    return Ok(true);
                }

                if node
                    .next()
                    .is_some_and(|n| n.node_type == NodeType::ExtensionNode)
                {
                    // Merge child extension at `cur_path` into this extension at `cur_path[..prev_len]`.
                    pending_deletes.insert(cur_path.to_vec());
                    cur_path.truncate(prev_len);
                    let mut next_node = node.take_next().ok_or_else(|| {
                        MptError::invalid("extension node missing child during merge")
                    })?;
                    let next_key = next_node.take_key_inline();
                    let next_next = next_node.take_next_arc();
                    node.extend_key(&next_key);
                    node.set_next_arc(next_next);
                } else {
                    cur_path.truncate(prev_len);
                }

                node.set_dirty();
                Ok(true)
            }
            NodeType::BranchNode => {
                let (target_index, sub_rem) = if rem.is_empty() {
                    (BRANCH_VALUE_INDEX, rem)
                } else {
                    (rem[0] as usize, &rem[1..])
                };
                if node.child(target_index).is_none() {
                    return Ok(false);
                }
                cur_path.push(target_index as u8);
                let deleted = {
                    let child = node
                        .get_child_mut(target_index)
                        .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                    Self::delete_at(
                        store,
                        node_cache,
                        pending_deletes,
                        profile,
                        child,
                        cur_path,
                        sub_rem,
                        depth + 1,
                    )
                };
                cur_path.pop();
                if !deleted? {
                    return Ok(false);
                }

                if node.child(target_index).is_some_and(|c| c.is_empty()) {
                    node.clear_child(target_index);
                }

                let mut indexes = [0u8; 2];
                let mut count = 0usize;
                for (i, slot) in node.children().iter().enumerate() {
                    if slot.as_ref().is_some_and(|c| !c.is_empty()) {
                        indexes[count] = i as u8;
                        count += 1;
                        if count > 1 {
                            node.set_dirty();
                            return Ok(true);
                        }
                    }
                }

                if count == 0 {
                    pending_deletes.insert(cur_path.to_vec());
                    *node = Node::new();
                    return Ok(true);
                }

                let last_index = indexes[0];
                let Some(last_child_arc) = node
                    .children_mut()
                    .and_then(|children| children[last_index as usize].take())
                else {
                    pending_deletes.insert(cur_path.to_vec());
                    *node = Node::new();
                    return Ok(true);
                };

                if last_index as usize == BRANCH_VALUE_INDEX {
                    // Promote slot-16 leaf from `cur_path || [16]` up to `cur_path`.
                    cur_path.push(PATH_VALUE_SLOT_SENTINEL);
                    let mut last_child = if last_child_arc.node_type == NodeType::HashNode {
                        Self::resolve_at(
                            store,
                            node_cache,
                            profile,
                            cur_path,
                            last_child_arc.hash(),
                        )?
                    } else {
                        match Arc::try_unwrap(last_child_arc) {
                            Ok(n) => n,
                            Err(arc) => (*arc).clone(),
                        }
                    };
                    if last_child.node_type != NodeType::LeafNode {
                        cur_path.pop();
                        return Err(MptError::invalid(
                            "branch value slot must resolve to a leaf node",
                        ));
                    }
                    pending_deletes.insert(cur_path.to_vec());
                    cur_path.pop();
                    last_child.set_dirty();
                    *node = last_child;
                    return Ok(true);
                }

                cur_path.push(last_index);
                let mut last_child = if last_child_arc.node_type == NodeType::HashNode {
                    Self::resolve_at(store, node_cache, profile, cur_path, last_child_arc.hash())?
                } else {
                    match Arc::try_unwrap(last_child_arc) {
                        Ok(n) => n,
                        Err(arc) => (*arc).clone(),
                    }
                };
                if last_child.node_type == NodeType::ExtensionNode {
                    // Collapse branch + child extension at `cur_path` into parent path.
                    pending_deletes.insert(cur_path.to_vec());
                    cur_path.pop();
                    last_child.prepend_key_byte(last_index);
                    last_child.set_dirty();
                    *node = last_child;
                } else {
                    cur_path.pop();
                    // `last_child` remains at its original physical path `cur_path || [last_index]`.
                    *node = Node::new_extension_from_slice(&[last_index], last_child)?;
                }
                Ok(true)
            }
        }
    }

    #[cfg_attr(not(feature = "parallel"), allow(clippy::only_used_in_recursion))]
    fn flush_dirty_node(
        node: &mut Node,
        cur_path: &mut NibblePathBuf,
        pending_deletes: &mut DeleteSink<'_>,
        profile: Option<&MptProfile>,
        encoded_writes: &mut MptEncodedPathNodes,
        allow_parallel: bool,
    ) -> MptResult<UInt256> {
        if !node.is_dirty() {
            if let Some(hash) = node.cached_hash_mut() {
                return Ok(hash);
            }
            return node.try_hash_mut_profiled(profile);
        }

        let (hash, val_start) = match node.node_type {
            NodeType::Empty => return Ok(UInt256::zero()),
            NodeType::HashNode => {
                node.clear_dirty();
                return node.cached_hash_mut().ok_or_else(|| {
                    MptError::invalid("hash node missing hash during path MPT flush")
                });
            }
            NodeType::LeafNode => {
                let value = node.value();
                let val_start = encoded_writes.begin_value(1 + get_var_size_bytes(value) + 1);
                {
                    let _ser = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    let buf = encoded_writes.buf_mut();
                    buf.push(NodeType::LeafNode.to_byte());
                    write_var_int(value.len() as u64, buf);
                    buf.extend_from_slice(value);
                }
                let hash = if let Some(cached) = node.cached_hash.get().copied() {
                    cached
                } else {
                    let _h = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    UInt256::from(Crypto::hash256(&encoded_writes.bytes()[val_start..]))
                };
                encoded_writes.buf_mut().push(1u8);
                (hash, val_start)
            }
            NodeType::ExtensionNode => {
                let child_hash = if node.next().is_some_and(|n| n.is_dirty()) {
                    let prev_len = cur_path.len();
                    cur_path.extend_from_slice(node.key());
                    let next = node.get_next_mut().ok_or_else(|| {
                        MptError::invalid("extension node without child during flush")
                    })?;
                    let res = Self::flush_dirty_node(
                        next,
                        cur_path,
                        pending_deletes,
                        profile,
                        encoded_writes,
                        allow_parallel,
                    );
                    cur_path.truncate(prev_len);
                    res?
                } else if let Some(next) = node.next() {
                    match next.node_type {
                        NodeType::HashNode => next.hash(),
                        _ => next.try_hash_profiled(profile)?,
                    }
                } else {
                    return Err(MptError::invalid(
                        "extension node without child during flush",
                    ));
                };
                let key = node.key();
                let val_start =
                    encoded_writes.begin_value(1 + get_var_size_bytes(key) + 1 + 32 + 1);
                {
                    let _ser = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    let buf = encoded_writes.buf_mut();
                    buf.push(NodeType::ExtensionNode.to_byte());
                    write_var_int(key.len() as u64, buf);
                    buf.extend_from_slice(key);
                    buf.push(NodeType::HashNode.to_byte());
                    buf.extend_from_slice(child_hash.as_ref());
                }
                let hash = if let Some(cached) = node.cached_hash.get().copied() {
                    cached
                } else {
                    let _h = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    UInt256::from(Crypto::hash256(&encoded_writes.bytes()[val_start..]))
                };
                encoded_writes.buf_mut().push(1u8);
                (hash, val_start)
            }
            NodeType::BranchNode => {
                #[cfg(feature = "parallel")]
                let run_parallel = allow_parallel
                    && Trie::<crate::MemorySnapshot>::count_dirty_nodes_up_to(node, 1024) >= 1024;
                #[cfg(not(feature = "parallel"))]
                let run_parallel = false;

                let Some(children) = node.children_mut() else {
                    return Err(MptError::invalid("branch node payload mismatch"));
                };
                let mut child_hashes: [Option<UInt256>; BRANCH_CHILD_COUNT] =
                    [None; BRANCH_CHILD_COUNT];
                let mut non_empty = 0usize;
                #[cfg(feature = "parallel")]
                if run_parallel {
                    use rayon::prelude::*;
                    let base_path = cur_path.as_slice();
                    let delete_lookup = match pending_deletes {
                        DeleteSink::Direct(set) => &**set,
                        DeleteSink::Deferred { lookup, .. } => *lookup,
                    };
                    let parts: Vec<
                        MptResult<(Option<UInt256>, Option<(MptEncodedPathNodes, Vec<Vec<u8>>)>)>,
                    > = children
                        .par_iter_mut()
                        .enumerate()
                        .map(|(idx, slot)| {
                            let Some(child_arc) = slot.as_mut() else {
                                return Ok((None, None));
                            };
                            if child_arc.is_dirty() {
                                let mut child_path = NibblePathBuf::from_slice(base_path);
                                child_path.push(idx as u8);
                                let child = Arc::make_mut(child_arc);
                                let mut child_encoded = MptEncodedPathNodes::new();
                                let mut cancelled = Vec::new();
                                let mut sink = DeleteSink::Deferred {
                                    lookup: delete_lookup,
                                    cancelled: &mut cancelled,
                                };
                                let h = Self::flush_dirty_node(
                                    child,
                                    &mut child_path,
                                    &mut sink,
                                    profile,
                                    &mut child_encoded,
                                    false,
                                )?;
                                Ok((Some(h), Some((child_encoded, cancelled))))
                            } else if !child_arc.is_empty() {
                                let h = match child_arc.node_type {
                                    NodeType::HashNode => child_arc.hash(),
                                    _ => child_arc.try_hash_profiled(profile)?,
                                };
                                Ok((Some(h), None))
                            } else {
                                Ok((None, None))
                            }
                        })
                        .collect();
                    for (idx, part) in parts.into_iter().enumerate() {
                        let (slot_hash, extra) = part?;
                        if let Some((child_encoded, cancelled)) = extra {
                            encoded_writes.append(&child_encoded)?;
                            for path in cancelled {
                                pending_deletes.cancel(&path);
                            }
                        }
                        if slot_hash.is_some() {
                            non_empty += 1;
                        }
                        child_hashes[idx] = slot_hash;
                    }
                }
                if !run_parallel {
                    for (idx, slot) in children.iter_mut().enumerate() {
                        let slot_hash = if let Some(child_arc) = slot.as_mut() {
                            if child_arc.is_dirty() {
                                cur_path.push(idx as u8);
                                let child = Arc::make_mut(child_arc);
                                let res = Self::flush_dirty_node(
                                    child,
                                    cur_path,
                                    pending_deletes,
                                    profile,
                                    encoded_writes,
                                    allow_parallel,
                                );
                                cur_path.pop();
                                Some(res?)
                            } else if !child_arc.is_empty() {
                                Some(match child_arc.node_type {
                                    NodeType::HashNode => child_arc.hash(),
                                    _ => child_arc.try_hash_profiled(profile)?,
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if slot_hash.is_some() {
                            non_empty += 1;
                        }
                        child_hashes[idx] = slot_hash;
                    }
                }

                let body_len = 1 + non_empty * 33 + (BRANCH_CHILD_COUNT - non_empty);
                let val_start = encoded_writes.begin_value(body_len + 1);
                {
                    let _ser = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    let buf = encoded_writes.buf_mut();
                    buf.push(NodeType::BranchNode.to_byte());
                    for slot_hash in &child_hashes {
                        if let Some(h) = slot_hash {
                            buf.push(NodeType::HashNode.to_byte());
                            buf.extend_from_slice(h.as_ref());
                        } else {
                            buf.push(NodeType::Empty.to_byte());
                        }
                    }
                }
                let hash = if let Some(cached) = node.cached_hash.get().copied() {
                    cached
                } else {
                    let _h = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    UInt256::from(Crypto::hash256(&encoded_writes.bytes()[val_start..]))
                };
                encoded_writes.buf_mut().push(1u8);
                (hash, val_start)
            }
        };

        node.set_cached_hash_mut(hash);
        node.clear_dirty();
        pending_deletes.cancel(cur_path.as_slice());
        {
            let _enc = MptProfileTimer::new(profile, MptProfileStage::NodeEncode);
            encoded_writes.finish_node(val_start, PATH_NODE_KEY_PREFIX, cur_path)?;
        }
        Ok(hash)
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn seek_node<T: MptStoreSnapshot>(
        store: &T,
        node_cache: Option<&GlobalNodeCache>,
        profile: Option<&MptProfile>,
        node: &mut Node,
        cur_path: &mut NibblePathBuf,
        rem: &[u8],
        depth: usize,
    ) -> MptResult<(Vec<u8>, Option<(Node, NibblePathBuf)>)> {
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("path MPT seek depth limit exceeded"));
        }
        match node.node_type {
            NodeType::LeafNode => {
                if rem.is_empty() {
                    Ok((Vec::new(), Some((node.clone(), cur_path.clone()))))
                } else {
                    Ok((Vec::new(), None))
                }
            }
            NodeType::Empty => Ok((Vec::new(), None)),
            NodeType::HashNode => {
                let resolved = Self::resolve_at(store, node_cache, profile, cur_path, node.hash())?;
                *node = resolved;
                Self::seek_node(store, node_cache, profile, node, cur_path, rem, depth + 1)
            }
            NodeType::BranchNode => {
                if rem.is_empty() {
                    Ok((Vec::new(), Some((node.clone(), cur_path.clone()))))
                } else {
                    let nibble = rem[0];
                    if node.child(nibble as usize).is_none() {
                        return Ok((Vec::new(), None));
                    }
                    cur_path.push(nibble);
                    let child = node
                        .get_child_mut(nibble as usize)
                        .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                    let res = Self::seek_node(
                        store,
                        node_cache,
                        profile,
                        child,
                        cur_path,
                        &rem[1..],
                        depth + 1,
                    );
                    cur_path.pop();
                    let (mut suffix, start) = res?;
                    if start.is_none() {
                        return Ok((Vec::new(), None));
                    }
                    let mut result = Vec::with_capacity(1 + suffix.len());
                    result.push(nibble);
                    result.append(&mut suffix);
                    Ok((result, start))
                }
            }
            NodeType::ExtensionNode => {
                if rem.is_empty() {
                    let mut child_store_path = cur_path.clone();
                    child_store_path.extend_from_slice(node.key());
                    let start = node.next().map(|n| ((**n).clone(), child_store_path));
                    return Ok((node.key().to_vec(), start));
                }
                if rem.starts_with(node.key()) {
                    let consumed = node.key().len();
                    let prev_len = cur_path.len();
                    cur_path.extend_from_slice(node.key());
                    let next = node
                        .get_next_mut()
                        .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    let res = Self::seek_node(
                        store,
                        node_cache,
                        profile,
                        next,
                        cur_path,
                        &rem[consumed..],
                        depth + 1,
                    );
                    cur_path.truncate(prev_len);
                    let (mut suffix, start) = res?;
                    if start.is_none() {
                        return Ok((Vec::new(), None));
                    }
                    let key = node.key();
                    let mut result = Vec::with_capacity(key.len() + suffix.len());
                    result.extend_from_slice(key);
                    result.append(&mut suffix);
                    Ok((result, start))
                } else if node.key().starts_with(rem) {
                    let mut child_store_path = cur_path.clone();
                    child_store_path.extend_from_slice(node.key());
                    let start = node.next().map(|n| ((**n).clone(), child_store_path));
                    Ok((node.key().to_vec(), start))
                } else {
                    Ok((Vec::new(), None))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn traverse<T: MptStoreSnapshot>(
        store: &T,
        node_cache: Option<&GlobalNodeCache>,
        profile: Option<&MptProfile>,
        node: &Node,
        key_nibbles: &mut Vec<u8>,
        store_path: &mut NibblePathBuf,
        from: &[u8],
        offset: usize,
        max_results: Option<usize>,
        results: &mut Vec<TrieEntry>,
        depth: usize,
    ) -> MptResult<()> {
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("path MPT traverse depth limit exceeded"));
        }
        if max_results.is_some_and(|limit| results.len() >= limit) {
            return Ok(());
        }
        match node.node_type {
            NodeType::LeafNode => {
                if from.len() <= offset && key_nibbles.as_slice() != from {
                    let key = from_nibbles(key_nibbles)?;
                    results.push(TrieEntry {
                        key,
                        value: node.value().to_vec(),
                    });
                }
            }
            NodeType::Empty => {}
            NodeType::HashNode => {
                let resolved =
                    Self::resolve_at(store, node_cache, profile, store_path, node.hash())?;
                Self::traverse(
                    store,
                    node_cache,
                    profile,
                    &resolved,
                    key_nibbles,
                    store_path,
                    from,
                    offset,
                    max_results,
                    results,
                    depth + 1,
                )?;
            }
            NodeType::BranchNode => {
                let children = node.children();
                if offset < from.len() {
                    for (i, child_slot) in children.iter().enumerate().take(BRANCH_CHILD_COUNT - 1)
                    {
                        if max_results.is_some_and(|limit| results.len() >= limit) {
                            break;
                        }
                        let nibble = i as u8;
                        let next_offset = match from[offset].cmp(&nibble) {
                            Ordering::Less => from.len(),
                            Ordering::Equal => offset + 1,
                            Ordering::Greater => continue,
                        };
                        let Some(child_arc) = child_slot.as_ref() else {
                            continue;
                        };
                        key_nibbles.push(nibble);
                        store_path.push(nibble);
                        let res = Self::traverse(
                            store,
                            node_cache,
                            profile,
                            child_arc.as_ref(),
                            key_nibbles,
                            store_path,
                            from,
                            next_offset,
                            max_results,
                            results,
                            depth + 1,
                        );
                        store_path.pop();
                        key_nibbles.pop();
                        res?;
                    }
                } else {
                    if let Some(child_arc) = children[BRANCH_VALUE_INDEX].as_ref() {
                        store_path.push(PATH_VALUE_SLOT_SENTINEL);
                        let res = Self::traverse(
                            store,
                            node_cache,
                            profile,
                            child_arc.as_ref(),
                            key_nibbles,
                            store_path,
                            from,
                            offset,
                            max_results,
                            results,
                            depth + 1,
                        );
                        store_path.pop();
                        res?;
                    }
                    for (i, child_slot) in children.iter().enumerate().take(BRANCH_CHILD_COUNT - 1)
                    {
                        if max_results.is_some_and(|limit| results.len() >= limit) {
                            break;
                        }
                        let Some(child_arc) = child_slot.as_ref() else {
                            continue;
                        };
                        let nibble = i as u8;
                        key_nibbles.push(nibble);
                        store_path.push(nibble);
                        let res = Self::traverse(
                            store,
                            node_cache,
                            profile,
                            child_arc.as_ref(),
                            key_nibbles,
                            store_path,
                            from,
                            offset,
                            max_results,
                            results,
                            depth + 1,
                        );
                        store_path.pop();
                        key_nibbles.pop();
                        res?;
                    }
                }
            }
            NodeType::ExtensionNode => {
                let ext_key = node.key();
                let prev_key_len = key_nibbles.len();
                key_nibbles.extend_from_slice(ext_key);
                let prev_len = store_path.len();
                store_path.extend_from_slice(ext_key);
                let res = if offset < from.len() && from[offset..].starts_with(ext_key) {
                    if let Some(child) = node.next() {
                        Self::traverse(
                            store,
                            node_cache,
                            profile,
                            child.as_ref(),
                            key_nibbles,
                            store_path,
                            from,
                            offset + ext_key.len(),
                            max_results,
                            results,
                            depth + 1,
                        )
                    } else {
                        Ok(())
                    }
                } else if from.len() <= offset || ext_key.cmp(&from[offset..]) == Ordering::Greater
                {
                    if let Some(child) = node.next() {
                        Self::traverse(
                            store,
                            node_cache,
                            profile,
                            child.as_ref(),
                            key_nibbles,
                            store_path,
                            from,
                            from.len(),
                            max_results,
                            results,
                            depth + 1,
                        )
                    } else {
                        Ok(())
                    }
                } else {
                    Ok(())
                };
                store_path.truncate(prev_len);
                key_nibbles.truncate(prev_key_len);
                res?;
            }
        }
        Ok(())
    }
}

#[inline]
fn encode_lookup_key_into<'a>(
    key: &[u8],
    buf: &'a mut [u8; MAX_KEY_LENGTH],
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
    // SAFETY: `nibble_len == key.len() * 2 <= MAX_KEY_LENGTH == buf.len()`, so
    // writing `2 * key.len()` bytes into `buf` is strictly in-bounds.
    unsafe {
        let dst = buf.as_mut_ptr();
        for (i, &byte) in key.iter().enumerate() {
            dst.add(i * 2).write(byte >> 4);
            dst.add(i * 2 + 1).write(byte & 0x0F);
        }
        Ok(core::slice::from_raw_parts(dst, nibble_len))
    }
}

#[inline]
fn ensure_value_length(value: &[u8]) -> MptResult<()> {
    if value.len() > MAX_VALUE_LENGTH {
        return Err(MptError::invalid(format!(
            "value length {} exceeds maximum {}",
            value.len(),
            MAX_VALUE_LENGTH
        )));
    }
    Ok(())
}

fn to_nibbles_checked(bytes: &[u8]) -> MptResult<Vec<u8>> {
    let nibble_len = bytes.len().saturating_mul(2);
    if nibble_len > MAX_KEY_LENGTH {
        return Err(MptError::key(format!(
            "key length {nibble_len} exceeds maximum {MAX_KEY_LENGTH}"
        )));
    }
    let mut out = Vec::with_capacity(nibble_len);
    for &byte in bytes {
        out.push(byte >> 4);
        out.push(byte & 0x0F);
    }
    Ok(out)
}

fn from_nibbles(path: &[u8]) -> MptResult<Vec<u8>> {
    if !path.len().is_multiple_of(2) {
        return Err(MptError::invalid("nibble path must have even length"));
    }
    let mut key = Vec::with_capacity(path.len() / 2);
    for chunk in path.chunks(2) {
        key.push((chunk[0] << 4) | (chunk[1] & 0x0F));
    }
    Ok(key)
}

#[inline]
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify_proof;
    use parking_lot::Mutex;
    use std::collections::{BTreeMap, HashMap};

    #[derive(Default)]
    struct CountingMemStore {
        data: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
    }

    impl CountingMemStore {
        fn len(&self) -> usize {
            self.data.lock().len()
        }
    }

    impl MptStoreSnapshot for CountingMemStore {
        fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
            Ok(self.data.lock().get(key).cloned())
        }

        fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
            self.data.lock().insert(key, value);
            Ok(())
        }

        fn delete(&self, key: Vec<u8>) -> MptResult<()> {
            self.data.lock().remove(&key);
            Ok(())
        }
    }

    /// Deterministic PRNG (xorshift64*) for reproducible property testing.
    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn next_usize(&mut self, max: usize) -> usize {
            (self.next_u64() as usize) % max
        }
    }

    #[test]
    fn randomized_differential_parity_vs_hash_trie_and_zero_orphans() {
        let hash_store = Arc::new(CountingMemStore::default());
        let path_store = Arc::new(CountingMemStore::default());
        let mut hash_trie = Trie::new(Arc::clone(&hash_store), None, true);
        let mut path_trie = PathTrie::new(Arc::clone(&path_store));
        let mut oracle = BTreeMap::<Vec<u8>, Vec<u8>>::new();

        // Key pool deliberately includes prefix keys (1B, 2B, 3B, 4B, 8B) to
        // stress branch slot-16 leaf promotion/demotion and extension splits/merges.
        let mut key_pool: Vec<Vec<u8>> = vec![
            vec![0x01],
            vec![0x01, 0x00],
            vec![0x01, 0x00, 0x01],
            vec![0x01, 0x00, 0x02],
            vec![0x01, 0x10],
            vec![0x01, 0x10, 0xAB, 0xCD],
            vec![0x01, 0x10, 0xAB, 0xCE],
            vec![0x02],
            vec![0x02, 0xFF],
            vec![0xFF, 0xFE],
            vec![0xFF, 0xFF],
        ];
        let mut rng = Rng(0xDEAD_BEEF_CAFE_1234);
        for _ in 0..80 {
            let len = 1 + rng.next_usize(6);
            let mut k = vec![0u8; len];
            for b in &mut k {
                // Constrained nibble alphabet forces dense branch collisions.
                let hi = (rng.next_u64() & 0x03) as u8;
                let lo = (rng.next_u64() & 0x03) as u8;
                *b = (hi << 4) | lo;
            }
            key_pool.push(k);
        }

        // Run 60 multi-op blocks with commits, dehydration, and cold reopen checks.
        for block in 0..60usize {
            let ops = 1 + rng.next_usize(20);
            for _ in 0..ops {
                let key = &key_pool[rng.next_usize(key_pool.len())];
                let do_delete = rng.next_usize(10) < 4;
                if do_delete {
                    let h_del = hash_trie.delete(key).expect("hash delete");
                    let p_del = path_trie.delete(key).expect("path delete");
                    let o_del = oracle.remove(key).is_some();
                    assert_eq!(h_del, o_del, "block {block} hash delete mismatch");
                    assert_eq!(p_del, o_del, "block {block} path delete mismatch");
                } else {
                    let vlen = rng.next_usize(16);
                    let mut val = vec![0u8; vlen];
                    for b in &mut val {
                        *b = (rng.next_u64() & 0xFF) as u8;
                    }
                    hash_trie.put(key, &val).expect("hash put");
                    path_trie.put(key, &val).expect("path put");
                    oracle.insert(key.clone(), val);
                }
            }

            hash_trie.commit().expect("hash commit");
            path_trie.commit().expect("path commit");

            let expected_root = hash_trie.root_hash();
            let actual_root = path_trie.root_hash();
            assert_eq!(
                actual_root, expected_root,
                "block {block}: PathTrie root hash diverged from hash-based Trie"
            );

            // Periodically dehydrate and reopen cold from `path_store` to prove
            // every persisted path key resolves cleanly with zero missing nodes.
            if block % 5 == 0 {
                path_trie.dehydrate_beyond_depth(2);
                if let Some(root_hash) = actual_root {
                    let mut reopened = PathTrie::open_verified(Arc::clone(&path_store), root_hash)
                        .expect("open_verified")
                        .expect("matching root");
                    assert_eq!(reopened.root_hash(), Some(root_hash));
                    for (k, expected_v) in oracle.iter().take(12) {
                        assert_eq!(reopened.get(k).expect("get"), Some(expected_v.clone()));
                        let hash_proof = hash_trie.try_get_proof(k).expect("hash proof").unwrap();
                        let path_proof = reopened.try_get_proof(k).expect("path proof").unwrap();
                        assert_eq!(
                            path_proof, hash_proof,
                            "block {block}: proof bytes differed for key {k:02x?}"
                        );
                        assert_eq!(
                            verify_proof(root_hash, k, &path_proof).expect("verify"),
                            *expected_v
                        );
                    }
                    // Verify find_limited parity across prefixes.
                    for prefix in [&[][..], &[0x01][..], &[0x01, 0x00][..]] {
                        let hf = hash_trie
                            .find_limited(prefix, None, Some(15))
                            .expect("hash find");
                        let pf = reopened
                            .find_limited(prefix, None, Some(15))
                            .expect("path find");
                        assert_eq!(
                            pf, hf,
                            "block {block}: find_limited mismatch for {prefix:02x?}"
                        );
                    }
                    path_trie = reopened;
                }
            }
        }

        // Verify path_store uses strictly fewer physical keys than archive hash_store.
        assert!(
            path_store.len() < hash_store.len(),
            "pruned path store ({}) should hold far fewer nodes than archive hash store ({})",
            path_store.len(),
            hash_store.len()
        );

        // Delete EVERY remaining key and assert ZERO orphan nodes remain in path_store!
        let remaining: Vec<Vec<u8>> = oracle.keys().cloned().collect();
        for key in remaining {
            assert!(path_trie.delete(&key).expect("final delete"));
        }
        path_trie.commit().expect("final commit");
        assert_eq!(path_trie.root_hash(), None);
        assert_eq!(
            path_store.len(),
            0,
            "all physical path keys must be cleaned up when trie becomes empty"
        );
    }

    #[test]
    fn open_verified_rejects_stale_pruned_root() {
        let store = Arc::new(CountingMemStore::default());
        let mut trie = PathTrie::new(Arc::clone(&store));
        trie.put(b"k1", b"v1").expect("put1");
        trie.commit().expect("commit1");
        let root1 = trie.root_hash().expect("root1");

        trie.put(b"k1", b"v2").expect("put2");
        trie.commit().expect("commit2");
        let root2 = trie.root_hash().expect("root2");
        assert_ne!(root1, root2);

        assert!(
            PathTrie::open_verified(Arc::clone(&store), root1)
                .expect("open1")
                .is_none(),
            "pruned historical root must fail closed"
        );
        assert!(
            PathTrie::open_verified(Arc::clone(&store), root2)
                .expect("open2")
                .is_some(),
            "current root must open cleanly"
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_path_node_key_prefix_and_injectivity() {
        let p1: [u8; 4] = kani::any();
        let p2: [u8; 4] = kani::any();
        let k1 = path_node_key(&p1);
        let k2 = path_node_key(&p2);
        assert!(k1.len() == 5);
        assert!(k1[0] == PATH_NODE_KEY_PREFIX);
        assert!(k1[1] == p1[0] && k1[2] == p1[1] && k1[3] == p1[2] && k1[4] == p1[3]);
        assert!((k1 == k2) == (p1 == p2));
    }

    #[kani::proof]
    fn prove_with_path_node_key_matches_heap_key() {
        let p: [u8; 4] = kani::any();
        let expected = path_node_key(&p);
        with_path_node_key(&p, |stack_bytes| {
            assert!(stack_bytes.len() == expected.len());
            assert!(
                stack_bytes[0] == expected[0]
                    && stack_bytes[1] == expected[1]
                    && stack_bytes[2] == expected[2]
                    && stack_bytes[3] == expected[3]
                    && stack_bytes[4] == expected[4]
            );
        });
    }
}
