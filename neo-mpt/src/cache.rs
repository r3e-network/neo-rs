mod global_cache;
mod snapshot;
#[cfg(test)]
mod tests;

pub use global_cache::{
    GLOBAL_NODE_CACHE, GlobalNodeCache, NODE_KEY_PREFIX, get_cache_count, get_cache_stats, node_key,
};
pub use snapshot::{MemorySnapshot, MptEncodedNodes, MptEncodedPathNodes, MptStoreSnapshot};

use super::error::{MptError, MptResult};
use super::node::Node;
use super::node_type::NodeType;
use super::profile::{MptProfile, MptProfileStage, MptProfileTimer};
use global_cache::UInt256HashBuilder;
use neo_primitives::UInt256;
use neo_primitives::codec::{MemoryReader, Serializable};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackState {
    None,
    Added,
    Changed,
    Deleted,
}

struct MptTrackable {
    /// Shared with [`GlobalNodeCache`] until a reference-count update detaches it.
    node: Option<Arc<Node>>,
    /// Pre-serialized node body (without trailing reference varint) staged directly
    /// from dirty flush, avoiding full `Node::clone()` and `Arc::new()` on the common
    /// non-full-state build/commit path. Hydrated lazily if resolved before commit.
    raw_body: Option<(Vec<u8>, NodeType)>,
    reference: u32,
    state: TrackState,
    initial_ref: u32,
}

impl MptTrackable {
    fn new(node: Option<Arc<Node>>) -> Self {
        let initial_ref = node.as_ref().map_or(0, |n| n.reference);
        Self {
            node,
            raw_body: None,
            reference: initial_ref,
            state: TrackState::None,
            initial_ref,
        }
    }

    #[inline]
    fn from_raw_added(body: Vec<u8>, node_type: NodeType) -> Self {
        Self {
            node: None,
            raw_body: Some((body, node_type)),
            reference: 1,
            state: TrackState::Added,
            initial_ref: 0,
        }
    }

    fn ensure_hydrated_node(&mut self, hash: &UInt256) -> MptResult<Option<&mut Arc<Node>>> {
        if self.node.is_none()
            && let Some((ref body, node_type)) = self.raw_body
        {
            let mut full = Vec::with_capacity(body.len() + 5);
            full.extend_from_slice(body);
            let encoded = super::node::codec::append_reference(full, node_type, self.reference);
            let mut reader = MemoryReader::new(&encoded);
            let mut node = Node::deserialize(&mut reader).map_err(MptError::from)?;
            if node.node_type == NodeType::HashNode {
                return Err(MptError::invalid("stored MPT node cannot be a hash node"));
            }
            node.set_cached_hash_mut(*hash);
            self.node = Some(Arc::new(node));
        }
        Ok(self.node.as_mut())
    }
}

/// Reusable heap allocations for [`super::Trie`] and [`MptCache`] across
/// consecutive block commits, keeping hash tables and scratch vectors warm.
pub struct MptScratch {
    pub(in crate::cache) entries: HashMap<UInt256, MptTrackable, UInt256HashBuilder>,
    pub(in crate::cache) fast_commit_nodes: HashMap<UInt256, Vec<u8>, UInt256HashBuilder>,
    pub(in crate::cache) prefetch_seen: std::collections::HashSet<UInt256, UInt256HashBuilder>,
    pub(in crate::cache) prefetch_candidates: Vec<UInt256>,
    pub(in crate::cache) prefetch_cold: Vec<UInt256>,
    pub(crate) nibble_arena: Vec<u8>,
    pub(crate) batch_ranges: Vec<(usize, usize)>,
    pub(crate) batch_items: Vec<super::trie::BatchItem>,
    pub(crate) prefetch_frontier: Vec<UInt256>,
    pub(crate) prefetch_active: Vec<usize>,
    pub(crate) flush_out: MptEncodedNodes,
    pub(crate) path_encoded_writes: MptEncodedPathNodes,
    pub(crate) path_pending_deletes: std::collections::HashSet<Vec<u8>>,
}

impl Default for MptScratch {
    fn default() -> Self {
        Self {
            entries: HashMap::with_hasher(UInt256HashBuilder),
            fast_commit_nodes: HashMap::with_hasher(UInt256HashBuilder),
            prefetch_seen: std::collections::HashSet::with_hasher(UInt256HashBuilder),
            prefetch_candidates: Vec::new(),
            prefetch_cold: Vec::new(),
            nibble_arena: Vec::new(),
            batch_ranges: Vec::new(),
            batch_items: Vec::new(),
            prefetch_frontier: Vec::new(),
            prefetch_active: Vec::new(),
            flush_out: MptEncodedNodes::new(),
            path_encoded_writes: MptEncodedPathNodes::new(),
            path_pending_deletes: std::collections::HashSet::new(),
        }
    }
}

impl std::fmt::Debug for MptScratch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MptScratch")
            .field("entries_cap", &self.entries.capacity())
            .field("fast_commit_cap", &self.fast_commit_nodes.capacity())
            .field("nibble_arena_cap", &self.nibble_arena.capacity())
            .finish_non_exhaustive()
    }
}

impl MptScratch {
    /// Creates an empty reusable MPT scratch buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Write-through cache mirroring the behaviour of the C# implementation.
///
/// Nodes are addressed by their hash and reference counted so that multiple
/// parents can point to the same subtree while it lives inside the cache.
pub struct MptCache<S>
where
    S: MptStoreSnapshot,
{
    store: Arc<S>,
    prefix: u8,
    entries: HashMap<UInt256, MptTrackable, UInt256HashBuilder>,
    fast_commit_nodes: HashMap<UInt256, Vec<u8>, UInt256HashBuilder>,
    prefetch_seen: std::collections::HashSet<UInt256, UInt256HashBuilder>,
    prefetch_candidates: Vec<UInt256>,
    prefetch_cold: Vec<UInt256>,
    use_global_cache: bool,
    node_cache: Option<Arc<GlobalNodeCache>>,
    full_state: bool,
    profile: Option<Arc<MptProfile>>,
}

impl<S> std::fmt::Debug for MptCache<S>
where
    S: MptStoreSnapshot,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MptCache")
            .field("prefix", &self.prefix)
            .field("entries", &self.entries.len())
            .field("use_global_cache", &self.use_global_cache)
            .field("full_state", &self.full_state)
            .finish_non_exhaustive()
    }
}

static FULL_STATE_FAST_COMMIT_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// Configures whether full-state MPT fast commit is enabled (defaults to `true`).
pub fn set_full_state_fast_commit_enabled(enabled: bool) {
    FULL_STATE_FAST_COMMIT_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

fn fast_full_state_commit_enabled() -> bool {
    FULL_STATE_FAST_COMMIT_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

impl<S> MptCache<S>
where
    S: MptStoreSnapshot,
{
    /// Creates a new cache backed by the given store snapshot with the specified key prefix.
    ///
    /// The process-wide [`GLOBAL_NODE_CACHE`] is not consulted; use
    /// [`MptCache::with_global_cache`] to opt in.
    pub fn new(store: Arc<S>, prefix: u8) -> Self {
        Self::with_global_cache(store, prefix, false)
    }

    /// Creates a cache that optionally reads through [`GLOBAL_NODE_CACHE`].
    ///
    /// Cached nodes carry a reference count that can lag the store, so the
    /// global cache must only be enabled when reference counts never drive
    /// deletion (full-state tries).
    pub fn with_global_cache(store: Arc<S>, prefix: u8, use_global_cache: bool) -> Self {
        Self {
            store,
            prefix,
            entries: HashMap::with_hasher(UInt256HashBuilder),
            fast_commit_nodes: HashMap::with_hasher(UInt256HashBuilder),
            prefetch_seen: std::collections::HashSet::with_hasher(UInt256HashBuilder),
            prefetch_candidates: Vec::new(),
            prefetch_cold: Vec::new(),
            use_global_cache,
            node_cache: None,
            full_state: false,
            profile: None,
        }
    }

    /// Creates a cache backed by a store-scoped [`GlobalNodeCache`].
    pub fn with_node_cache(
        store: Arc<S>,
        prefix: u8,
        node_cache: Option<Arc<GlobalNodeCache>>,
    ) -> Self {
        Self {
            node_cache,
            ..Self::with_global_cache(store, prefix, false)
        }
    }

    /// Creates a cache backed by a store-scoped [`GlobalNodeCache`] and
    /// recycled hash-table allocations from `scratch`.
    pub(crate) fn with_node_cache_and_scratch(
        store: Arc<S>,
        prefix: u8,
        node_cache: Option<Arc<GlobalNodeCache>>,
        scratch: &mut MptScratch,
    ) -> Self {
        let mut entries = std::mem::replace(
            &mut scratch.entries,
            HashMap::with_hasher(UInt256HashBuilder),
        );
        entries.clear();
        let mut fast_commit_nodes = std::mem::replace(
            &mut scratch.fast_commit_nodes,
            HashMap::with_hasher(UInt256HashBuilder),
        );
        fast_commit_nodes.clear();
        let mut prefetch_seen = std::mem::replace(
            &mut scratch.prefetch_seen,
            std::collections::HashSet::with_hasher(UInt256HashBuilder),
        );
        prefetch_seen.clear();
        let mut prefetch_candidates = std::mem::take(&mut scratch.prefetch_candidates);
        prefetch_candidates.clear();
        let mut prefetch_cold = std::mem::take(&mut scratch.prefetch_cold);
        prefetch_cold.clear();
        Self {
            store,
            prefix,
            entries,
            fast_commit_nodes,
            prefetch_seen,
            prefetch_candidates,
            prefetch_cold,
            use_global_cache: false,
            node_cache,
            full_state: false,
            profile: None,
        }
    }

    /// Clears and moves this cache's internal hash tables back into `scratch`
    /// for reuse across blocks.
    pub(crate) fn return_scratch(&mut self, scratch: &mut MptScratch) {
        self.entries.clear();
        self.fast_commit_nodes.clear();
        self.prefetch_seen.clear();
        self.prefetch_candidates.clear();
        self.prefetch_cold.clear();
        scratch.entries =
            std::mem::replace(&mut self.entries, HashMap::with_hasher(UInt256HashBuilder));
        scratch.fast_commit_nodes = std::mem::replace(
            &mut self.fast_commit_nodes,
            HashMap::with_hasher(UInt256HashBuilder),
        );
        scratch.prefetch_seen = std::mem::replace(
            &mut self.prefetch_seen,
            std::collections::HashSet::with_hasher(UInt256HashBuilder),
        );
        scratch.prefetch_candidates = std::mem::take(&mut self.prefetch_candidates);
        scratch.prefetch_cold = std::mem::take(&mut self.prefetch_cold);
    }

    /// The store-scoped node cache, or else [`GLOBAL_NODE_CACHE`] when the
    /// cache was set to read through it.
    fn active_cache(
        node_cache: Option<&Arc<GlobalNodeCache>>,
        use_global_cache: bool,
    ) -> Option<&GlobalNodeCache> {
        match node_cache {
            Some(cache) => Some(cache.as_ref()),
            None if use_global_cache => Some(&GLOBAL_NODE_CACHE),
            None => None,
        }
    }

    pub(crate) fn set_full_state(&mut self, full_state: bool) {
        self.full_state = full_state;
    }

    pub(crate) fn use_fast_full_state_commit(&self) -> bool {
        self.full_state && fast_full_state_commit_enabled()
    }

    pub(crate) fn has_entry(&self, hash: &UInt256) -> bool {
        self.entries.contains_key(hash)
    }

    #[inline]
    fn has_mutated_entry(&self, hash: &UInt256) -> bool {
        self.entries
            .get(hash)
            .is_some_and(|entry| entry.state != TrackState::None)
    }

    pub(crate) fn extend_fast_commit_nodes(&mut self, batch: Vec<(UInt256, Vec<u8>)>) {
        if batch.is_empty() {
            return;
        }
        self.fast_commit_nodes.reserve(batch.len());
        for (hash, encoded) in batch {
            if !self.has_mutated_entry(&hash) {
                self.fast_commit_nodes.entry(hash).or_insert(encoded);
            }
        }
    }

    pub(crate) fn stage_fast_full_state_node_encoded(
        &mut self,
        hash: UInt256,
        node_type: NodeType,
        preimage: Vec<u8>,
    ) -> MptResult<bool> {
        match self.fast_commit_nodes.entry(hash) {
            Entry::Occupied(_) => Ok(false),
            Entry::Vacant(vacant) => {
                let _timer =
                    MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::NodeEncode);
                vacant.insert(Node::stored_bytes_from_preimage(preimage, node_type, 1));
                Ok(true)
            }
        }
    }

    pub(crate) fn set_profile(&mut self, profile: Option<Arc<MptProfile>>) {
        self.profile = profile;
    }

    /// Resolves the node identified by the supplied hash if present either in the
    /// in-memory cache or the underlying store.
    pub fn resolve(&mut self, hash: &UInt256) -> MptResult<Option<Node>> {
        let mut resolved = self.resolve_node(hash)?;
        if let Some(node) = resolved.as_mut() {
            node.clear_cached_hash();
        }
        Ok(resolved)
    }

    /// Resolves the node while keeping its pre-cached hash intact for internal trie operations.
    pub(crate) fn resolve_node(&mut self, hash: &UInt256) -> MptResult<Option<Node>> {
        if !self.fast_commit_nodes.is_empty()
            && let Some(bytes) = self.fast_commit_nodes.get(hash)
        {
            let mut reader = MemoryReader::new(bytes);
            let node = Node::deserialize(&mut reader).map_err(MptError::from)?;
            if node.node_type == NodeType::HashNode {
                return Err(MptError::invalid("stored MPT node cannot be a hash node"));
            }
            node.set_cached_hash(*hash);
            return Ok(Some(node));
        }
        let entry = self.resolve_internal(hash)?;
        let node_opt = entry.ensure_hydrated_node(hash)?;
        Ok(node_opt.map(|node| node.as_ref().clone()))
    }

    /// Batch-resolves cold node hashes from `GlobalNodeCache` and `store.try_multi_get_nodes`,
    /// populating `self.entries` and `GlobalNodeCache` so subsequent traversals hit memory.
    pub(crate) fn prefetch_nodes(
        &mut self,
        hashes: &[UInt256],
        profile: Option<&MptProfile>,
    ) -> MptResult<usize> {
        if hashes.is_empty() {
            return Ok(0);
        }

        let Self {
            store,
            prefix,
            entries,
            prefetch_seen: seen,
            prefetch_candidates: candidate_hashes,
            prefetch_cold: cold_hashes,
            use_global_cache,
            node_cache,
            ..
        } = self;
        let active_cache = Self::active_cache(node_cache.as_ref(), *use_global_cache);

        seen.clear();
        seen.reserve(hashes.len());
        candidate_hashes.clear();
        cold_hashes.clear();
        if active_cache.is_some() {
            candidate_hashes.reserve(hashes.len());
        } else {
            cold_hashes.reserve(hashes.len());
        }
        let mut resolved = 0usize;

        for &hash in hashes {
            if !seen.insert(hash) || entries.contains_key(&hash) {
                continue;
            }
            if active_cache.is_some() {
                candidate_hashes.push(hash);
            } else {
                cold_hashes.push(hash);
            }
        }

        if let Some(cache) = active_cache
            && !candidate_hashes.is_empty()
        {
            let cached_batch = {
                let _timer = MptProfileTimer::new(profile, MptProfileStage::NodeCache);
                cache.get_batch(candidate_hashes)
            };
            for (&hash, cached_opt) in candidate_hashes.iter().zip(cached_batch) {
                if let Some(cached_arc) = cached_opt {
                    entries.insert(hash, MptTrackable::new(Some(cached_arc)));
                    resolved += 1;
                } else {
                    cold_hashes.push(hash);
                }
            }
        }

        if cold_hashes.is_empty() {
            return Ok(resolved);
        }

        let raw_nodes = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::NodeRead);
            store.try_multi_get_nodes(*prefix, cold_hashes)?
        };

        #[cfg_attr(not(feature = "parallel"), allow(clippy::redundant_else))]
        let decoded: Vec<(UInt256, Option<Node>)> = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::NodeDeserialize);
            #[cfg(feature = "parallel")]
            let use_parallel = cold_hashes.len() >= 16;
            #[cfg(not(feature = "parallel"))]
            let use_parallel = false;
            if use_parallel {
                #[cfg(feature = "parallel")]
                {
                    use rayon::prelude::*;
                    cold_hashes
                        .par_iter()
                        .zip(raw_nodes.into_par_iter())
                        .map(|(hash, bytes_opt)| match bytes_opt {
                            Some(bytes) => {
                                let mut reader = MemoryReader::new(&bytes);
                                let node =
                                    Node::deserialize(&mut reader).map_err(MptError::from)?;
                                if node.node_type == NodeType::HashNode {
                                    return Err(MptError::invalid(
                                        "stored MPT node cannot be a hash node",
                                    ));
                                }
                                node.set_cached_hash(*hash);
                                Ok((*hash, Some(node)))
                            }
                            None => Ok((*hash, None)),
                        })
                        .collect::<MptResult<Vec<_>>>()?
                }
                #[cfg(not(feature = "parallel"))]
                unreachable!()
            } else {
                cold_hashes
                    .iter()
                    .copied()
                    .zip(raw_nodes)
                    .map(|(hash, bytes_opt)| match bytes_opt {
                        Some(bytes) => {
                            let mut reader = MemoryReader::new(&bytes);
                            let node = Node::deserialize(&mut reader).map_err(MptError::from)?;
                            if node.node_type == NodeType::HashNode {
                                return Err(MptError::invalid(
                                    "stored MPT node cannot be a hash node",
                                ));
                            }
                            node.set_cached_hash(hash);
                            Ok((hash, Some(node)))
                        }
                        None => Ok((hash, None)),
                    })
                    .collect::<MptResult<Vec<_>>>()?
            }
        };

        let mut cache_batch = active_cache.map(|_| Vec::with_capacity(decoded.len()));
        for (hash, node_opt) in decoded {
            if let Some(node) = node_opt {
                let node_arc = Arc::new(node);
                if let Some(ref mut batch) = cache_batch {
                    batch.push((hash, Arc::clone(&node_arc)));
                }
                entries.insert(hash, MptTrackable::new(Some(node_arc)));
                resolved += 1;
            }
        }
        if let (Some(cache), Some(batch)) = (active_cache, cache_batch) {
            cache.put_batch(batch);
        }

        Ok(resolved)
    }

    /// Adds or updates the supplied node inside the cache.
    pub fn put_node(&mut self, node: Node) -> MptResult<()> {
        let _ = self.put_node_with_hint(node, false)?;
        Ok(())
    }

    /// Adds or updates the supplied node inside the cache, returning `true` if the node
    /// did not exist in the persistent store prior to this cache session (`initial_ref == 0`).
    ///
    /// When `known_absent_in_store` is `true` (because at least one child of this node has
    /// `initial_ref == 0`), a vacant entry in `self.entries` skips querying the underlying
    /// persistent store. Full-state mode also skips this lookup: its reference counts are
    /// never used to prune history, and [`MptStoreSnapshot::put_full_state`] upserts the
    /// content-addressed body without claiming that the node was previously absent.
    /// Stages a freshly hashed dirty node using its already-computed preimage body,
    /// avoiding a full subtree `Node::clone()` and `Arc::new()` on non-full-state commits.
    pub(crate) fn put_flushed_node_preimage(
        &mut self,
        hash: UInt256,
        node: &mut Node,
        preimage: Vec<u8>,
        known_absent_in_store: bool,
    ) -> MptResult<bool> {
        let node_type = node.node_type;
        node.clear_dirty();

        if known_absent_in_store || self.use_fast_full_state_commit() {
            return match self.entries.entry(hash) {
                Entry::Occupied(occupied) => {
                    let entry = occupied.into_mut();
                    if entry.node.is_some() || entry.raw_body.is_some() {
                        entry.reference = entry.reference.saturating_add(1);
                        if let Some(existing) = entry.node.as_mut() {
                            Arc::make_mut(existing).reference = entry.reference;
                        }
                    } else {
                        entry.raw_body = Some((preimage, node_type));
                        entry.reference = 1;
                    }
                    entry.state = if entry.initial_ref > 0 {
                        TrackState::Changed
                    } else {
                        TrackState::Added
                    };
                    Ok(entry.initial_ref == 0)
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(MptTrackable::from_raw_added(preimage, node_type));
                    Ok(true)
                }
            };
        }

        let entry = self.resolve_internal(&hash)?;
        let initial_ref = entry.initial_ref;
        if entry.node.is_some() || entry.raw_body.is_some() {
            entry.reference = entry.reference.saturating_add(1);
            if let Some(existing) = entry.node.as_mut() {
                Arc::make_mut(existing).reference = entry.reference;
            }
        } else {
            entry.raw_body = Some((preimage, node_type));
            entry.reference = 1;
        }
        entry.state = if initial_ref > 0 {
            TrackState::Changed
        } else {
            TrackState::Added
        };
        Ok(initial_ref == 0)
    }

    pub(crate) fn put_node_with_hint(
        &mut self,
        mut node: Node,
        known_absent_in_store: bool,
    ) -> MptResult<bool> {
        node.clear_dirty();
        let hash = node.try_hash()?;

        if known_absent_in_store || self.use_fast_full_state_commit() {
            return match self.entries.entry(hash) {
                Entry::Occupied(occupied) => {
                    let entry = occupied.into_mut();
                    if entry.node.is_some() || entry.raw_body.is_some() {
                        entry.reference = entry.reference.saturating_add(1);
                        if let Some(existing) = entry.node.as_mut() {
                            Arc::make_mut(existing).reference = entry.reference;
                        }
                    } else {
                        node.reference = 1;
                        entry.reference = 1;
                        entry.node = Some(Arc::new(node));
                    }
                    entry.state = if entry.initial_ref > 0 {
                        TrackState::Changed
                    } else {
                        TrackState::Added
                    };
                    Ok(entry.initial_ref == 0)
                }
                Entry::Vacant(vacant) => {
                    node.reference = 1;
                    vacant.insert(MptTrackable {
                        node: Some(Arc::new(node)),
                        raw_body: None,
                        reference: 1,
                        state: TrackState::Added,
                        initial_ref: 0,
                    });
                    Ok(true)
                }
            };
        }

        let entry = self.resolve_internal(&hash)?;
        let initial_ref = entry.initial_ref;
        if entry.node.is_some() || entry.raw_body.is_some() {
            entry.reference = entry.reference.saturating_add(1);
            if let Some(existing) = entry.node.as_mut() {
                Arc::make_mut(existing).reference = entry.reference;
            }
        } else {
            node.reference = 1;
            entry.reference = 1;
            entry.node = Some(Arc::new(node));
        }
        entry.state = if initial_ref > 0 {
            TrackState::Changed
        } else {
            TrackState::Added
        };
        Ok(initial_ref == 0)
    }

    /// Decrements the reference count for the node or marks it for deletion when it
    /// is no longer referenced.
    pub fn delete_node(&mut self, hash: UInt256) -> MptResult<()> {
        let entry = self.resolve_internal(&hash)?;
        let initial_ref = entry.initial_ref;
        if entry.node.is_none() && entry.raw_body.is_none() {
            return Ok(());
        }
        let still_referenced = if entry.reference > 1 {
            entry.reference -= 1;
            if let Some(slot) = entry.node.as_mut() {
                Arc::make_mut(slot).reference = entry.reference;
            }
            true
        } else {
            false
        };
        if still_referenced {
            entry.state = if initial_ref > 0 {
                TrackState::Changed
            } else {
                TrackState::Added
            };
        } else {
            entry.node = None;
            entry.raw_body = None;
            entry.reference = 0;
            entry.state = if initial_ref > 0 {
                TrackState::Deleted
            } else {
                TrackState::None
            };
        }
        Ok(())
    }

    fn delete_committed_node(
        store: &S,
        prefix: u8,
        hash: &UInt256,
        active_cache: Option<&GlobalNodeCache>,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::NodeWrite);
            store.delete_node(prefix, hash)?;
        }
        if let Some(cache) = active_cache {
            cache.remove(hash);
        }
        Ok(())
    }

    /// Flushes the pending changes to the underlying store.
    pub fn commit(&mut self) -> MptResult<()> {
        let mut direct_batch = MptEncodedNodes::new();
        self.commit_with_fast_batch(&mut direct_batch)
    }

    /// Flushes `direct_batch` (when produced by fused full-state flushing) together
    /// with any pending cache entries to the underlying store, leaving the encoded
    /// arena backing allocations reusable by the caller.
    pub(crate) fn commit_with_fast_batch(
        &mut self,
        direct_batch: &mut MptEncodedNodes,
    ) -> MptResult<()> {
        let active_cache = Self::active_cache(self.node_cache.as_ref(), self.use_global_cache);
        if self.use_fast_full_state_commit() {
            if !self.entries.is_empty() && !direct_batch.is_empty() {
                direct_batch.retain(|hash| !self.has_mutated_entry(hash));
            }
            if !self.fast_commit_nodes.is_empty() {
                for (hash, data) in self.fast_commit_nodes.drain() {
                    direct_batch.push_slice(hash, &data);
                }
            }
            if !self.entries.is_empty() {
                for (hash, entry) in self.entries.drain() {
                    match entry.state {
                        TrackState::None => {}
                        TrackState::Added | TrackState::Changed => {
                            let data = if let Some((body, node_type)) = entry.raw_body {
                                let _timer = MptProfileTimer::new(
                                    self.profile.as_deref(),
                                    MptProfileStage::NodeEncode,
                                );
                                super::node::codec::append_reference(
                                    body,
                                    node_type,
                                    entry.reference,
                                )
                            } else {
                                let node = entry
                                    .node
                                    .as_ref()
                                    .ok_or_else(|| MptError::invalid("cache entry missing node"))?;
                                let _timer = MptProfileTimer::new(
                                    self.profile.as_deref(),
                                    MptProfileStage::NodeEncode,
                                );
                                node.stored_bytes()?
                            };
                            direct_batch.push_slice(hash, &data);
                        }
                        TrackState::Deleted => {
                            Self::delete_committed_node(
                                &self.store,
                                self.prefix,
                                &hash,
                                active_cache,
                                self.profile.as_deref(),
                            )?;
                        }
                    }
                }
            }
            if !direct_batch.is_empty() {
                if let Some(cache) = active_cache {
                    let _timer =
                        MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::NodeCache);
                    cache.remove_batch(direct_batch.iter().map(|(hash, _)| hash));
                }
                let _timer =
                    MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::NodeWrite);
                self.store
                    .put_full_state_nodes_encoded(self.prefix, direct_batch)?;
                direct_batch.clear();
            }
            return Ok(());
        }

        let mut cache_updates = active_cache.map(|_| Vec::with_capacity(self.entries.len()));
        for (hash, entry) in self.entries.drain() {
            match entry.state {
                TrackState::None => {}
                TrackState::Added | TrackState::Changed => {
                    let (data, cached_node) = if let Some((body, node_type)) = entry.raw_body {
                        let data = {
                            let _timer = MptProfileTimer::new(
                                self.profile.as_deref(),
                                MptProfileStage::NodeEncode,
                            );
                            super::node::codec::append_reference(body, node_type, entry.reference)
                        };
                        let cached = if active_cache.is_some() {
                            let mut reader = MemoryReader::new(&data);
                            let mut hydrated =
                                Node::deserialize(&mut reader).map_err(MptError::from)?;
                            hydrated.set_cached_hash_mut(hash);
                            Some(Arc::new(hydrated))
                        } else {
                            None
                        };
                        (data, cached)
                    } else {
                        let node = entry
                            .node
                            .as_ref()
                            .ok_or_else(|| MptError::invalid("cache entry missing node"))?;
                        let data = {
                            let _timer = MptProfileTimer::new(
                                self.profile.as_deref(),
                                MptProfileStage::NodeEncode,
                            );
                            node.stored_bytes()?
                        };
                        let cached = active_cache.map(|_| Arc::new(node.to_cached_node(hash)));
                        (data, cached)
                    };
                    {
                        let _timer = MptProfileTimer::new(
                            self.profile.as_deref(),
                            MptProfileStage::NodeWrite,
                        );
                        self.store.put_with_hint_node(
                            self.prefix,
                            &hash,
                            data,
                            entry.initial_ref == 0,
                        )?;
                    }
                    if let (Some(batch), Some(cached)) = (cache_updates.as_mut(), cached_node) {
                        batch.push((hash, cached));
                    }
                }
                TrackState::Deleted => {
                    Self::delete_committed_node(
                        &self.store,
                        self.prefix,
                        &hash,
                        active_cache,
                        self.profile.as_deref(),
                    )?;
                }
            }
        }
        if let (Some(cache), Some(batch)) = (active_cache, cache_updates)
            && !batch.is_empty()
        {
            let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::NodeCache);
            cache.put_batch(batch);
        }
        Ok(())
    }

    fn resolve_internal(&mut self, hash: &UInt256) -> MptResult<&mut MptTrackable> {
        let Self {
            store,
            prefix,
            entries,
            use_global_cache,
            node_cache,
            profile,
            ..
        } = self;

        match entries.entry(*hash) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let active_cache = Self::active_cache(node_cache.as_ref(), *use_global_cache);
                let node = Self::load_from_store_snapshot(
                    store,
                    *prefix,
                    hash,
                    active_cache,
                    profile.as_deref(),
                )?;
                Ok(entry.insert(MptTrackable::new(node)))
            }
        }
    }

    fn load_from_store_snapshot(
        store: &S,
        prefix: u8,
        hash: &UInt256,
        active_cache: Option<&GlobalNodeCache>,
        profile: Option<&MptProfile>,
    ) -> MptResult<Option<Arc<Node>>> {
        // A hit returns the cached Arc itself; the caller detaches a node when
        // it needs to mutate one. The store key is built only after a miss.
        let cached = match active_cache {
            Some(cache) => {
                let _timer = MptProfileTimer::new(profile, MptProfileStage::NodeCache);
                cache.get(hash)
            }
            None => None,
        };
        if let Some(cached_arc) = cached {
            return Ok(Some(cached_arc));
        }

        let mut parsed: Option<MptResult<Node>> = None;
        let found = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::NodeRead);
            store.with_node_bytes(prefix, hash, &mut |bytes| {
                let _deser = MptProfileTimer::new(profile, MptProfileStage::NodeDeserialize);
                let mut reader = MemoryReader::new(bytes);
                parsed = Some(Node::deserialize(&mut reader).map_err(MptError::from));
            })?
        };
        if !found {
            return Ok(None);
        }
        let node = {
            let node = parsed.expect("visitor ran when found")?;
            if node.node_type == NodeType::HashNode {
                return Err(MptError::invalid("stored MPT node cannot be a hash node"));
            }
            node
        };
        node.set_cached_hash(*hash);
        let node_arc = Arc::new(node);
        if let Some(cache) = active_cache {
            cache.put(*hash, Arc::clone(&node_arc));
        }
        Ok(Some(node_arc))
    }
}

#[cfg(test)]
mod neg_cache_tests {
    use super::*;
    use crate::tests::mpt_tests::MockStore;
    use neo_primitives::codec::SerializableExtensions;

    #[test]
    fn test_neg_cache_fast_commit() {
        let store = Arc::new(MockStore::new());
        let mut cache = MptCache::new(Arc::clone(&store), 0x01);
        cache.full_state = true;
        assert!(cache.use_fast_full_state_commit());

        let node = Node::new_leaf(b"hello".to_vec());
        let hash = node.hash();
        let encoded = node.to_array().unwrap();

        // Populate TrackState::None negative entry in cache.entries.
        assert!(cache.resolve(&hash).unwrap().is_none());
        assert!(cache.has_entry(&hash));

        // Fast full-state commit must still persist the newly created node.
        let mut direct_batch = MptEncodedNodes::new();
        direct_batch.push_slice(hash, &encoded);
        cache.commit_with_fast_batch(&mut direct_batch).unwrap();

        let mut fresh = MptCache::new(store, 0x01);
        assert!(fresh.resolve(&hash).unwrap().is_some());
    }
}
