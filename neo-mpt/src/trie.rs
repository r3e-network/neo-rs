use super::MptCache;
use super::cache::{
    GlobalNodeCache, MptEncodedNodes, MptScratch, MptStoreSnapshot, NODE_KEY_PREFIX,
};
use super::error::{MptError, MptResult};
use super::node::{BRANCH_CHILD_COUNT, BRANCH_VALUE_INDEX, MAX_KEY_LENGTH, MAX_VALUE_LENGTH, Node};
use super::node_type::NodeType;
use super::profile::{MptProfile, MptProfileStage, MptProfileTimer};
use super::proof_cache::{
    CommittedRoot, ProofBundle, ProofCache, ProofCacheKey, ProofCacheNamespace,
    speculative_root_error,
};
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

mod lookup;
mod proof;
mod update;

pub use proof::verify_proof;
pub(crate) use proof::{verify_proof_slices, verify_proof_slices_with};
pub(crate) use update::BatchItem;

/// Merkle Patricia Trie backed by an [`MptStoreSnapshot`].
pub struct Trie<S>
where
    S: MptStoreSnapshot,
{
    cache: MptCache<S>,
    root: Node,
    full_state: bool,
    profile: Option<Arc<MptProfile>>,
    nibble_arena: Vec<u8>,
    batch_ranges: Vec<(usize, usize)>,
    batch_items: Vec<BatchItem>,
    prefetch_frontier: Vec<UInt256>,
    prefetch_active: Vec<usize>,
    flush_out: MptEncodedNodes,
}

impl<S> std::fmt::Debug for Trie<S>
where
    S: MptStoreSnapshot,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Trie")
            .field("cache", &self.cache)
            .field("full_state", &self.full_state)
            .finish_non_exhaustive()
    }
}

impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    /// Returns the canonical hash of an empty MPT node (`Hash256([NodeType::Empty])`),
    /// matching C# `Neo.Cryptography.MPTTrie.Trie.EmptyRootHash`.
    #[must_use]
    pub fn empty_root_hash() -> UInt256 {
        static EMPTY_ROOT_HASH: std::sync::OnceLock<UInt256> = std::sync::OnceLock::new();
        *EMPTY_ROOT_HASH.get_or_init(|| Node::new().hash())
    }

    #[inline]
    fn root_node_from_option(root: Option<UInt256>) -> Node {
        match root {
            None => Node::new(),
            Some(r) if r.is_zero() || r == Self::empty_root_hash() => Node::new(),
            Some(r) => Node::new_hash(r),
        }
    }

    /// Creates a new trie instance using the supplied store snapshot and optional root hash.
    pub fn new(store: Arc<S>, root: Option<UInt256>, full_state: bool) -> Self {
        let mut cache = MptCache::with_global_cache(store, NODE_KEY_PREFIX, full_state);
        cache.set_full_state(full_state);
        let root_node = Self::root_node_from_option(root);
        Self {
            cache,
            root: root_node,
            full_state,
            profile: None,
            nibble_arena: Vec::new(),
            batch_ranges: Vec::new(),
            batch_items: Vec::new(),
            prefetch_frontier: Vec::new(),
            prefetch_active: Vec::new(),
            flush_out: MptEncodedNodes::new(),
        }
    }

    /// Creates a new trie instance backed by a store-scoped [`GlobalNodeCache`].
    pub fn new_with_node_cache(
        store: Arc<S>,
        root: Option<UInt256>,
        full_state: bool,
        node_cache: Option<Arc<GlobalNodeCache>>,
    ) -> Self {
        let root_node = Self::root_node_from_option(root);
        Self::new_with_root_node(store, root_node, full_state, node_cache)
    }

    /// Creates a new trie instance starting from a pre-resolved root [`Node`].
    pub fn new_with_root_node(
        store: Arc<S>,
        root_node: Node,
        full_state: bool,
        node_cache: Option<Arc<GlobalNodeCache>>,
    ) -> Self {
        let mut cache = MptCache::with_node_cache(store, NODE_KEY_PREFIX, node_cache);
        cache.set_full_state(full_state);
        Self {
            cache,
            root: root_node,
            full_state,
            profile: None,
            nibble_arena: Vec::new(),
            batch_ranges: Vec::new(),
            batch_items: Vec::new(),
            prefetch_frontier: Vec::new(),
            prefetch_active: Vec::new(),
            flush_out: MptEncodedNodes::new(),
        }
    }

    /// Creates a new trie instance starting from a pre-resolved root [`Node`]
    /// and recycling heap buffers from `scratch`.
    pub fn new_with_root_node_and_scratch(
        store: Arc<S>,
        root_node: Node,
        full_state: bool,
        node_cache: Option<Arc<GlobalNodeCache>>,
        scratch: &mut MptScratch,
    ) -> Self {
        let mut cache =
            MptCache::with_node_cache_and_scratch(store, NODE_KEY_PREFIX, node_cache, scratch);
        cache.set_full_state(full_state);
        let mut nibble_arena = std::mem::take(&mut scratch.nibble_arena);
        nibble_arena.clear();
        let mut batch_ranges = std::mem::take(&mut scratch.batch_ranges);
        batch_ranges.clear();
        let mut batch_items = std::mem::take(&mut scratch.batch_items);
        batch_items.clear();
        let mut prefetch_frontier = std::mem::take(&mut scratch.prefetch_frontier);
        prefetch_frontier.clear();
        let mut prefetch_active = std::mem::take(&mut scratch.prefetch_active);
        prefetch_active.clear();
        let mut flush_out = std::mem::take(&mut scratch.flush_out);
        flush_out.clear();
        Self {
            cache,
            root: root_node,
            full_state,
            profile: None,
            nibble_arena,
            batch_ranges,
            batch_items,
            prefetch_frontier,
            prefetch_active,
            flush_out,
        }
    }

    /// Consumes this trie, returning its updated root [`Node`] and returning
    /// cleared internal scratch allocations back into `scratch`.
    pub fn into_root_node_and_scratch(mut self, scratch: &mut MptScratch) -> Node {
        self.cache.return_scratch(scratch);
        self.nibble_arena.clear();
        self.batch_ranges.clear();
        self.batch_items.clear();
        self.prefetch_frontier.clear();
        self.prefetch_active.clear();
        self.flush_out.clear();
        scratch.nibble_arena = std::mem::take(&mut self.nibble_arena);
        scratch.batch_ranges = std::mem::take(&mut self.batch_ranges);
        scratch.batch_items = std::mem::take(&mut self.batch_items);
        scratch.prefetch_frontier = std::mem::take(&mut self.prefetch_frontier);
        scratch.prefetch_active = std::mem::take(&mut self.prefetch_active);
        scratch.flush_out = std::mem::take(&mut self.flush_out);
        std::mem::take(&mut self.root)
    }

    /// Attaches an observation-only profiler to this trie and its node cache.
    #[must_use]
    pub fn with_profile(mut self, profile: Arc<MptProfile>) -> Self {
        self.cache.set_profile(Some(Arc::clone(&profile)));
        self.profile = Some(profile);
        self
    }

    /// Returns a reference to the current root node.
    pub const fn root(&self) -> &Node {
        &self.root
    }

    /// Takes ownership of the current in-memory root [`Node`], leaving an empty node in its place.
    pub fn take_root(&mut self) -> Node {
        std::mem::take(&mut self.root)
    }

    /// Returns the current root hash if the trie is not empty.
    pub fn root_hash(&self) -> Option<UInt256> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::RootHash);
        if self.root.is_empty() {
            None
        } else {
            if self.root.is_dirty() {
                if Self::count_dirty_nodes_up_to(&self.root, update::PARALLEL_HASH_MIN_DIRTY_NODES)
                    >= update::PARALLEL_HASH_MIN_DIRTY_NODES
                {
                    let _ = Self::parallel_hash_subtrees(&self.root, self.profile.as_deref());
                } else {
                    let _ = Self::serial_hash_subtrees(&self.root, self.profile.as_deref());
                }
            }
            Some(self.root.hash())
        }
    }

    /// Enumerates key/value pairs under the supplied prefix, optionally resuming from `from`.
    pub fn find(&mut self, prefix: &[u8], from: Option<&[u8]>) -> MptResult<Vec<TrieEntry>> {
        self.find_limited(prefix, from, None)
    }

    /// Enumerates up to `max_results` key/value pairs under `prefix`, optionally resuming from `from`.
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

        let path = Self::ensure_prefix(prefix)?;
        let from_path = from.map(Self::ensure_prefix).transpose()?;

        if let Some(ref from_vec) = from_path
            && from_vec.len() > MAX_KEY_LENGTH
        {
            return Err(MptError::key(
                "`from` key length exceeds maximum".to_string(),
            ));
        }

        let (mut resolved_path, start) = Self::seek_node(&mut self.cache, &mut self.root, &path)?;

        let mut offset = 0;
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
        Self::traverse(
            &mut self.cache,
            start.as_ref(),
            &mut resolved_path,
            from_path.as_deref().unwrap_or(&[]),
            offset,
            max_results,
            &mut results,
        )?;
        Ok(results)
    }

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
        let out = &mut buf[..nibble_len];
        for (dst, &byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(key.iter()) {
            dst[0] = byte >> 4;
            dst[1] = byte & 0x0F;
        }
        Ok(&buf[..nibble_len])
    }

    fn ensure_prefix(key: &[u8]) -> MptResult<Vec<u8>> {
        let path = Self::to_nibbles(key);
        if path.len() > MAX_KEY_LENGTH {
            return Err(MptError::key(format!(
                "key length {} exceeds maximum {}",
                path.len(),
                MAX_KEY_LENGTH
            )));
        }
        Ok(path)
    }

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

    /// Optimized nibble conversion with pre-allocated capacity.
    fn to_nibbles(bytes: &[u8]) -> Vec<u8> {
        let mut result = Vec::with_capacity(bytes.len() * 2);
        for byte in bytes {
            result.push(byte >> 4);
            result.push(byte & 0x0F);
        }
        result
    }

    fn from_nibbles(path: &[u8]) -> MptResult<Vec<u8>> {
        if !path.len().is_multiple_of(2) {
            return Err(MptError::invalid("nibble path must have even length"));
        }
        let mut key = Vec::with_capacity(path.len() / 2);
        for chunk in path.chunks(2) {
            let hi = chunk[0] << 4;
            let lo = chunk[1] & 0x0F;
            key.push(hi | lo);
        }
        Ok(key)
    }

    /// Optimized common prefix length calculation.
    fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
        a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
    }
}

/// Key/value entry returned by trie enumeration helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrieEntry {
    /// The nibble-encoded key for this entry.
    pub key: Vec<u8>,
    /// The value stored at this key.
    pub value: Vec<u8>,
}
