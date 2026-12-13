use super::super::error::{MptError, MptResult};
use super::super::node_type::NodeType;
use super::super::profile::{MptProfile, MptProfileStage, MptProfileTimer};
use super::{BRANCH_CHILD_COUNT, Node, NodeBody, NodeHashCache};
use crate::Crypto;
use neo_primitives::UInt256;
use parking_lot::RwLock;
use std::collections::HashSet;
use std::mem;
use std::sync::Arc;
use tracing::error;

impl Node {
    /// Sets the known hash on a node (e.g. immediately after deserializing by hash key).
    #[inline]
    pub fn set_cached_hash(&self, hash: UInt256) {
        if !matches!(self.body, NodeBody::Hash(_)) {
            self.hash_cache
                .write()
                .get_or_insert_with(Default::default)
                .hash = Some(hash);
        }
    }

    /// Clears the cached hash without changing the dirty flag.
    #[inline]
    pub fn clear_cached_hash(&self) {
        if !matches!(self.body, NodeBody::Hash(_)) {
            let mut guard = self.hash_cache.write();
            if let Some(cache) = guard.as_mut() {
                if cache.preimage.is_none() {
                    *guard = None;
                } else {
                    cache.hash = None;
                }
            }
        }
    }

    /// Marks the node as dirty causing its cached hash to be recomputed next time.
    #[inline]
    pub fn set_dirty(&mut self) {
        self.dirty = !matches!(self.body, NodeBody::Hash(_));
        *self.hash_cache.get_mut() = None;
    }

    /// Lock-free `&mut Node` variant of preimage extraction.
    pub(crate) fn take_hash_preimage_mut(&mut self) -> Option<Vec<u8>> {
        self.hash_cache
            .get_mut()
            .as_mut()
            .and_then(|cache| cache.preimage.take())
    }

    /// Lock-free `&mut Node` variant of [`Self::set_hash_preimage`].
    pub(crate) fn set_hash_preimage_mut(&mut self, bytes: Vec<u8>) {
        self.hash_cache
            .get_mut()
            .get_or_insert_with(Default::default)
            .preimage = Some(bytes);
    }

    /// Converts a committed node into the compact representation stored in `GlobalNodeCache`,
    /// where all non-empty children are `HashNode`s and the node's own hash is pre-cached.
    #[must_use]
    pub fn to_cached_node(&self, hash: UInt256) -> Self {
        match &self.body {
            NodeBody::Branch(children) => Self {
                node_type: NodeType::BranchNode,
                dirty: false,
                reference: self.reference,
                hash_cache: RwLock::new(Some(Box::new(NodeHashCache {
                    hash: Some(hash),
                    preimage: None,
                }))),
                body: NodeBody::Branch(Box::new(std::array::from_fn(|i| {
                    let c = &children[i];
                    match c.node_type {
                        NodeType::Empty => Self::empty_arc(),
                        NodeType::HashNode => Arc::clone(c),
                        _ => Arc::new(Self::new_hash(c.hash())),
                    }
                }))),
            },
            NodeBody::Extension { key, next } => Self {
                node_type: NodeType::ExtensionNode,
                dirty: false,
                reference: self.reference,
                hash_cache: RwLock::new(Some(Box::new(NodeHashCache {
                    hash: Some(hash),
                    preimage: None,
                }))),
                body: NodeBody::Extension {
                    key: key.clone(),
                    next: next.as_ref().map(|n| match n.node_type {
                        NodeType::Empty => Self::empty_arc(),
                        NodeType::HashNode => Arc::clone(n),
                        _ => Arc::new(Self::new_hash(n.hash())),
                    }),
                },
            },
            NodeBody::Leaf(value) => Self {
                node_type: NodeType::LeafNode,
                dirty: false,
                reference: self.reference,
                hash_cache: RwLock::new(Some(Box::new(NodeHashCache {
                    hash: Some(hash),
                    preimage: None,
                }))),
                body: NodeBody::Leaf(value.clone()),
            },
            NodeBody::Hash(_) => Self::new_hash(hash),
            NodeBody::Empty => Self::new(),
        }
    }

    /// Returns `(nodes, estimated_bytes)` for resolved nodes retained by this root.
    ///
    /// Hash-only and empty sentinels are excluded. Shared subtrees are counted
    /// once; the estimate includes owned buffers but not allocator or lock overhead.
    #[must_use]
    pub fn resolved_retention_stats(&self) -> (usize, usize) {
        let mut visited = HashSet::<*const Self>::new();
        let mut pending = vec![self];
        let mut nodes = 0usize;
        let mut bytes = 0usize;
        while let Some(node) = pending.pop() {
            if matches!(node.body, NodeBody::Hash(_) | NodeBody::Empty) || !visited.insert(node) {
                continue;
            }
            nodes += 1;
            let preimage_cap = node
                .hash_cache
                .read()
                .as_ref()
                .and_then(|cache| cache.preimage.as_ref())
                .map_or(0, |v| v.len());
            bytes = bytes
                .saturating_add(mem::size_of::<Self>())
                .saturating_add(preimage_cap);
            match &node.body {
                NodeBody::Branch(children) => {
                    bytes = bytes.saturating_add(BRANCH_CHILD_COUNT * mem::size_of::<Arc<Self>>());
                    pending.extend(children.iter().map(Arc::as_ref));
                }
                NodeBody::Extension { key, next } => {
                    bytes = bytes.saturating_add(key.capacity());
                    if let Some(next) = next {
                        pending.push(next.as_ref());
                    }
                }
                NodeBody::Leaf(value) => {
                    bytes = bytes.saturating_add(value.capacity());
                }
                NodeBody::Hash(_) | NodeBody::Empty => {}
            }
        }
        (nodes, bytes)
    }

    /// Returns `true` if more than `limit` unique resolved nodes are retained by
    /// this root, exiting early without traversing the remaining subtree.
    #[must_use]
    pub fn exceeds_resolved_nodes(&self, limit: usize) -> bool {
        let mut visited = HashSet::<*const Self>::with_capacity(limit.min(4096));
        let mut pending = vec![self];
        let mut nodes = 0usize;
        while let Some(node) = pending.pop() {
            if matches!(node.body, NodeBody::Hash(_) | NodeBody::Empty) || !visited.insert(node) {
                continue;
            }
            nodes += 1;
            if nodes > limit {
                return true;
            }
            match &node.body {
                NodeBody::Branch(children) => {
                    pending.extend(children.iter().map(Arc::as_ref));
                }
                NodeBody::Extension {
                    next: Some(next), ..
                } => {
                    pending.push(next.as_ref());
                }
                _ => {}
            }
        }
        false
    }

    /// Replaces clean resolved subtrees deeper than `remaining_depth` with `HashNode`
    /// stubs so a retained warm root stays within bounded memory while lower levels
    /// continue to be served by `GlobalNodeCache` and the persistent store.
    ///
    /// Nodes that are dirty or have no cached hash are left untouched.
    pub fn dehydrate_beyond_depth(&mut self, remaining_depth: usize) -> usize {
        self.dehydrate_beyond_depth_with_visitor(remaining_depth, &mut |_, _| {})
    }

    /// Same as [`Self::dehydrate_beyond_depth`], invoking `on_collapse` for each
    /// resolved subtree node right before its depth-cutoff branch is stubbed out.
    pub fn dehydrate_beyond_depth_with_visitor<F>(
        &mut self,
        remaining_depth: usize,
        on_collapse: &mut F,
    ) -> usize
    where
        F: FnMut(UInt256, &Self),
    {
        if self.dirty {
            return 0;
        }
        if remaining_depth == 0 {
            if !matches!(
                self.body,
                NodeBody::Branch(_) | NodeBody::Extension { .. } | NodeBody::Leaf(_)
            ) {
                return 0;
            }
            let cached = self.hash_cache.read().as_ref().and_then(|cache| cache.hash);
            if let Some(hash) = cached {
                visit_resolved_subtree_for_cache(self, hash, on_collapse);
                *self = Self::new_hash(hash);
                return 1;
            }
            return 0;
        }

        let next_depth = remaining_depth - 1;
        let mut collapsed = 0usize;
        match &mut self.body {
            NodeBody::Branch(children) => {
                for child_arc in children.iter_mut() {
                    if !matches!(
                        child_arc.body,
                        NodeBody::Branch(_) | NodeBody::Extension { .. } | NodeBody::Leaf(_)
                    ) || child_arc.dirty
                    {
                        continue;
                    }
                    if next_depth == 0 {
                        let cached = child_arc
                            .hash_cache
                            .read()
                            .as_ref()
                            .and_then(|cache| cache.hash);
                        if let Some(hash) = cached {
                            visit_resolved_subtree_for_cache(child_arc, hash, on_collapse);
                            *child_arc = Arc::new(Self::new_hash(hash));
                            collapsed += 1;
                        }
                    } else {
                        collapsed += Arc::make_mut(child_arc)
                            .dehydrate_beyond_depth_with_visitor(next_depth, on_collapse);
                    }
                }
            }
            NodeBody::Extension { next, .. } => {
                if let Some(next_arc) = next
                    && matches!(
                        next_arc.body,
                        NodeBody::Branch(_) | NodeBody::Extension { .. } | NodeBody::Leaf(_)
                    )
                    && !next_arc.dirty
                {
                    if next_depth == 0 {
                        let cached = next_arc
                            .hash_cache
                            .read()
                            .as_ref()
                            .and_then(|cache| cache.hash);
                        if let Some(hash) = cached {
                            visit_resolved_subtree_for_cache(next_arc, hash, on_collapse);
                            *next_arc = Arc::new(Self::new_hash(hash));
                            collapsed += 1;
                        }
                    } else {
                        collapsed += Arc::make_mut(next_arc)
                            .dehydrate_beyond_depth_with_visitor(next_depth, on_collapse);
                    }
                }
            }
            _ => {}
        }
        collapsed
    }

    /// Computes the node hash (Hash256 of the serialized payload without the reference).
    pub fn hash(&self) -> UInt256 {
        match self.try_hash() {
            Ok(hash) => hash,
            Err(err) => {
                error!(?err, "Failed to compute MPT node hash");
                UInt256::zero()
            }
        }
    }

    /// Attempts to compute the node hash, returning an error if serialization fails.
    pub fn try_hash(&self) -> MptResult<UInt256> {
        self.try_hash_profiled(None)
    }

    /// Computes a node hash while optionally observing serialization and Hash256.
    pub(crate) fn try_hash_profiled(&self, profile: Option<&MptProfile>) -> MptResult<UInt256> {
        if let NodeBody::Hash(hash) = self.body {
            return Ok(hash);
        }
        if let Some(hash) = self.hash_cache.read().as_ref().and_then(|cache| cache.hash) {
            return Ok(hash);
        }

        let data = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
            self.to_array_without_reference_profiled(profile)?
        };
        let hash_bytes = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
            Crypto::hash256(&data)
        };
        let hash = UInt256::from_bytes(&hash_bytes).map_err(MptError::from)?;
        let mut guard = self.hash_cache.write();
        let cache = guard.get_or_insert_with(Default::default);
        cache.hash = Some(hash);
        cache.preimage = Some(data);
        Ok(hash)
    }

    /// Lock-free `&mut Node` hash computation used by single-threaded flush traversal.
    pub(crate) fn try_hash_mut_profiled(
        &mut self,
        profile: Option<&MptProfile>,
    ) -> MptResult<UInt256> {
        if let NodeBody::Hash(hash) = self.body {
            return Ok(hash);
        }
        if let Some(hash) = self
            .hash_cache
            .get_mut()
            .as_ref()
            .and_then(|cache| cache.hash)
        {
            return Ok(hash);
        }

        let data = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
            self.to_array_without_reference_profiled(profile)?
        };
        let hash_bytes = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
            Crypto::hash256(&data)
        };
        let hash = UInt256::from_bytes(&hash_bytes).map_err(MptError::from)?;
        let cache = self
            .hash_cache
            .get_mut()
            .get_or_insert_with(Default::default);
        cache.hash = Some(hash);
        cache.preimage = Some(data);
        Ok(hash)
    }
}

fn visit_resolved_subtree_for_cache<F>(root: &Node, root_hash: UInt256, on_collapse: &mut F)
where
    F: FnMut(UInt256, &Node),
{
    let mut stack = vec![(Some(root_hash), root)];
    while let Some((known_hash, node)) = stack.pop() {
        if node.dirty
            || !matches!(
                node.body,
                NodeBody::Branch(_) | NodeBody::Extension { .. } | NodeBody::Leaf(_)
            )
        {
            continue;
        }
        let Some(hash) =
            known_hash.or_else(|| node.hash_cache.read().as_ref().and_then(|cache| cache.hash))
        else {
            continue;
        };
        on_collapse(hash, node);
        match &node.body {
            NodeBody::Branch(children) => {
                for child in children.iter() {
                    stack.push((None, child.as_ref()));
                }
            }
            NodeBody::Extension {
                next: Some(next), ..
            } => {
                stack.push((None, next.as_ref()));
            }
            _ => {}
        }
    }
}
