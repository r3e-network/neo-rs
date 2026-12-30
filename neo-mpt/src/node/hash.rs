#![allow(unsafe_code)]
use super::super::error::MptResult;
use super::super::node_type::NodeType;
use super::super::profile::{MptProfile, MptProfileStage, MptProfileTimer};
use super::{BRANCH_CHILD_COUNT, Node, NodeBody};
use neo_cryptography::Crypto;
use neo_primitives::UInt256;
use std::collections::HashSet;
use std::mem;
use std::sync::Arc;
use std::sync::OnceLock;
use tracing::error;

impl Node {
    /// Sets the known hash on a node (e.g. immediately after deserializing by hash key).
    #[inline]
    pub fn set_cached_hash(&self, hash: UInt256) {
        if !matches!(self.body, NodeBody::Hash(_)) {
            let _ = self.cached_hash.set(hash);
        }
    }

    /// Clears the cached hash without changing the dirty flag.
    #[inline]
    pub fn clear_cached_hash(&mut self) {
        if !matches!(self.body, NodeBody::Hash(_)) {
            let _ = self.cached_hash.take();
        }
    }

    /// Marks the node as dirty causing its cached hash to be recomputed next time.
    #[inline]
    pub fn set_dirty(&mut self) {
        self.dirty = !matches!(self.body, NodeBody::Hash(_));
        let _ = self.cached_hash.take();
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
                cached_hash: cached_hash_lock(hash),
                body: NodeBody::Branch(Box::new(std::array::from_fn(|i| {
                    children[i].as_ref().and_then(|c| match c.node_type {
                        NodeType::Empty => None,
                        NodeType::HashNode => Some(Arc::clone(c)),
                        _ => Some(Arc::new(Self::new_hash(c.hash()))),
                    })
                }))),
            },
            NodeBody::Extension { key, next } => Self {
                node_type: NodeType::ExtensionNode,
                dirty: false,
                reference: self.reference,
                cached_hash: cached_hash_lock(hash),
                body: NodeBody::Extension {
                    key: key.clone(),
                    next: next.as_ref().map(|n| match n.node_type {
                        NodeType::Empty => Arc::new(Self::new()),
                        NodeType::HashNode => Arc::clone(n),
                        _ => Arc::new(Self::new_hash(n.hash())),
                    }),
                },
            },
            NodeBody::Leaf(value) => Self {
                node_type: NodeType::LeafNode,
                dirty: false,
                reference: self.reference,
                cached_hash: cached_hash_lock(hash),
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
        // Defer allocating a deduplication `HashSet` until a shared `Arc` node
        // is actually encountered (most warm tries are uniquely owned trees).
        let mut visited: Option<HashSet<*const Self>> = None;
        let mut pending: Vec<(&Self, bool)> = Vec::with_capacity(64);
        pending.push((self, false));
        let mut nodes = 0usize;
        let mut bytes = 0usize;
        while let Some((node, is_shared)) = pending.pop() {
            if matches!(node.body, NodeBody::Hash(_) | NodeBody::Empty) {
                continue;
            }
            if is_shared {
                let set = visited.get_or_insert_with(|| HashSet::with_capacity(64));
                if !set.insert(node) {
                    continue;
                }
            }
            nodes += 1;
            bytes = bytes.saturating_add(mem::size_of::<Self>());
            match &node.body {
                NodeBody::Branch(children) => {
                    bytes = bytes
                        .saturating_add(BRANCH_CHILD_COUNT * mem::size_of::<Option<Arc<Self>>>());
                    for child in children.iter().flatten() {
                        pending.push((child.as_ref(), Arc::strong_count(child) > 1));
                    }
                }
                NodeBody::Extension { key, next } => {
                    if key.spilled() {
                        bytes = bytes.saturating_add(key.capacity());
                    }
                    if let Some(next) = next {
                        pending.push((next.as_ref(), Arc::strong_count(next) > 1));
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
        // Most warm tries are uniquely owned trees (`Arc::strong_count == 1`),
        // so defer allocating a deduplication `HashSet` until a shared `Arc`
        // node is actually encountered.
        let mut visited: Option<HashSet<*const Self>> = None;
        let mut pending: Vec<(&Self, bool)> = Vec::with_capacity(64);
        pending.push((self, false));
        let mut nodes = 0usize;
        while let Some((node, is_shared)) = pending.pop() {
            if matches!(node.body, NodeBody::Hash(_) | NodeBody::Empty) {
                continue;
            }
            if is_shared {
                let set = visited.get_or_insert_with(|| HashSet::with_capacity(64));
                if !set.insert(node) {
                    continue;
                }
            }
            nodes += 1;
            if nodes > limit {
                return true;
            }
            match &node.body {
                NodeBody::Branch(children) => {
                    for child in children.iter().flatten() {
                        pending.push((child.as_ref(), Arc::strong_count(child) > 1));
                    }
                }
                NodeBody::Extension {
                    next: Some(next), ..
                } => {
                    pending.push((next.as_ref(), Arc::strong_count(next) > 1));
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
            let cached = self.cached_hash.get().copied();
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
                for slot in children.iter_mut() {
                    let Some(child_arc) = slot else {
                        continue;
                    };
                    if !matches!(
                        child_arc.body,
                        NodeBody::Branch(_) | NodeBody::Extension { .. } | NodeBody::Leaf(_)
                    ) || child_arc.dirty
                    {
                        continue;
                    }
                    if next_depth == 0 {
                        let cached = child_arc.cached_hash.get().copied();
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
                        let cached = next_arc.cached_hash.get().copied();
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

    /// Zero-allocation stack computation of a node's canonical Hash256.
    fn compute_hash_no_alloc(&self, profile: Option<&MptProfile>) -> MptResult<UInt256> {
        #[inline(always)]
        unsafe fn write_var_int_ptr(value: u64, dst: *mut u8) -> usize {
            // SAFETY: Caller guarantees `dst` has at least 9 writable bytes.
            unsafe {
                if value < 0xFD {
                    dst.write(value as u8);
                    1
                } else if value <= 0xFFFF {
                    dst.write(0xFD);
                    core::ptr::write_unaligned(dst.add(1).cast::<u16>(), (value as u16).to_le());
                    3
                } else if value <= 0xFFFF_FFFF {
                    dst.write(0xFE);
                    core::ptr::write_unaligned(dst.add(1).cast::<u32>(), (value as u32).to_le());
                    5
                } else {
                    dst.write(0xFF);
                    core::ptr::write_unaligned(dst.add(1).cast::<u64>(), value.to_le());
                    9
                }
            }
        }

        match &self.body {
            NodeBody::Hash(hash) => Ok(*hash),
            NodeBody::Empty => {
                let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                Ok(UInt256::from(Crypto::hash256(&[NodeType::Empty.to_byte()])))
            }
            NodeBody::Leaf(value) => {
                let mut hdr = mem::MaybeUninit::<[u8; 10]>::uninit();
                let base = hdr.as_mut_ptr().cast::<u8>();
                // SAFETY: `hdr` has 10 writable bytes (`1` tag + at most `9` varint bytes).
                let hdr_slice = unsafe {
                    base.write(NodeType::LeafNode.to_byte());
                    let hdr_len = 1 + write_var_int_ptr(value.len() as u64, base.add(1));
                    core::slice::from_raw_parts(base, hdr_len)
                };
                let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                Ok(UInt256::from(Crypto::hash256_chunks(&[
                    hdr_slice,
                    value.as_slice(),
                ])))
            }
            NodeBody::Extension { key, next } => {
                if let Some(next) = next
                    && key.len() <= super::MAX_KEY_LENGTH
                {
                    let mut buf =
                        mem::MaybeUninit::<[u8; 1 + 9 + super::MAX_KEY_LENGTH + 33]>::uninit();
                    let base = buf.as_mut_ptr().cast::<u8>();
                    let child_hash = match &next.body {
                        NodeBody::Empty => None,
                        NodeBody::Hash(h) => Some(*h),
                        NodeBody::Branch(_) | NodeBody::Extension { .. } | NodeBody::Leaf(_) => {
                            Some(next.try_hash_profiled(profile)?)
                        }
                    };
                    // SAFETY: `key.len() <= MAX_KEY_LENGTH`, so total written bytes
                    // `<= 1 + 9 + MAX_KEY_LENGTH + 33 == buf.len()`.
                    let encoded = unsafe {
                        let mut p = base;
                        p.write(NodeType::ExtensionNode.to_byte());
                        p = p.add(1);
                        p = p.add(write_var_int_ptr(key.len() as u64, p));
                        if !key.is_empty() {
                            core::ptr::copy_nonoverlapping(key.as_ptr(), p, key.len());
                            p = p.add(key.len());
                        }
                        if let Some(h) = child_hash {
                            p.write(NodeType::HashNode.to_byte());
                            core::ptr::copy_nonoverlapping(h.as_ref().as_ptr(), p.add(1), 32);
                            p = p.add(33);
                        } else {
                            p.write(NodeType::Empty.to_byte());
                            p = p.add(1);
                        }
                        core::slice::from_raw_parts(base, p.offset_from(base) as usize)
                    };
                    let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    return Ok(UInt256::from(Crypto::hash256(encoded)));
                }
                let data = {
                    let _timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    self.to_array_without_reference_profiled(profile)?
                };
                let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                Ok(UInt256::from(Crypto::hash256(&data)))
            }
            NodeBody::Branch(children) => {
                let mut buf = mem::MaybeUninit::<[u8; 1 + BRANCH_CHILD_COUNT * 33]>::uninit();
                let base = buf.as_mut_ptr().cast::<u8>();
                let mut pos = 1usize;
                // SAFETY: `buf` holds `1 + BRANCH_CHILD_COUNT * 33` bytes; writing 1 tag byte
                // plus at most 33 bytes per child (`children.len() == BRANCH_CHILD_COUNT`)
                // stays strictly in-bounds.
                unsafe {
                    base.write(NodeType::BranchNode.to_byte());
                }
                for slot in children {
                    if let Some(child) = slot.as_deref() {
                        match &child.body {
                            NodeBody::Empty => {
                                // SAFETY: `pos < 1 + BRANCH_CHILD_COUNT * 33`.
                                unsafe {
                                    base.add(pos).write(NodeType::Empty.to_byte());
                                }
                                pos += 1;
                            }
                            NodeBody::Hash(h) => {
                                // SAFETY: `pos + 33 <= 1 + BRANCH_CHILD_COUNT * 33`.
                                unsafe {
                                    let p = base.add(pos);
                                    p.write(NodeType::HashNode.to_byte());
                                    core::ptr::copy_nonoverlapping(
                                        h.as_ref().as_ptr(),
                                        p.add(1),
                                        32,
                                    );
                                }
                                pos += 33;
                            }
                            NodeBody::Branch(_)
                            | NodeBody::Extension { .. }
                            | NodeBody::Leaf(_) => {
                                let h = child.try_hash_profiled(profile)?;
                                // SAFETY: `pos + 33 <= 1 + BRANCH_CHILD_COUNT * 33`.
                                unsafe {
                                    let p = base.add(pos);
                                    p.write(NodeType::HashNode.to_byte());
                                    core::ptr::copy_nonoverlapping(
                                        h.as_ref().as_ptr(),
                                        p.add(1),
                                        32,
                                    );
                                }
                                pos += 33;
                            }
                        }
                    } else {
                        // SAFETY: `pos < 1 + BRANCH_CHILD_COUNT * 33`.
                        unsafe {
                            base.add(pos).write(NodeType::Empty.to_byte());
                        }
                        pos += 1;
                    }
                }
                // SAFETY: `base[..pos]` was fully initialized above.
                let encoded = unsafe { core::slice::from_raw_parts(base, pos) };
                let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                Ok(UInt256::from(Crypto::hash256(encoded)))
            }
        }
    }

    /// Computes a node hash while optionally observing serialization and Hash256.
    pub(crate) fn try_hash_profiled(&self, profile: Option<&MptProfile>) -> MptResult<UInt256> {
        if let NodeBody::Hash(hash) = self.body {
            return Ok(hash);
        }
        if let Some(&hash) = self.cached_hash.get() {
            return Ok(hash);
        }

        let hash = self.compute_hash_no_alloc(profile)?;
        let _ = self.cached_hash.set(hash);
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
        if let Some(hash) = self.cached_hash.get_mut() {
            return Ok(*hash);
        }

        let hash = self.compute_hash_no_alloc(profile)?;
        let _ = self.cached_hash.set(hash);
        Ok(hash)
    }

    /// Serializes the node body once (without reference) and returns both its
    /// cached/computed hash and the serialized preimage, avoiding per-node
    /// `cached_preimage` storage on `Node`.
    pub(crate) fn try_hash_and_encode_mut(
        &mut self,
        profile: Option<&MptProfile>,
    ) -> MptResult<(UInt256, Vec<u8>)> {
        let data = {
            let _timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
            self.to_array_without_reference_profiled(profile)?
        };
        let hash = if let NodeBody::Hash(hash) = self.body {
            hash
        } else if let Some(hash) = self.cached_hash.get_mut() {
            *hash
        } else {
            let hash_bytes = {
                let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                Crypto::hash256(&data)
            };
            let hash = UInt256::from(hash_bytes);
            let _ = self.cached_hash.set(hash);
            hash
        };
        Ok((hash, data))
    }
}

#[inline]
fn cached_hash_lock(hash: UInt256) -> OnceLock<UInt256> {
    let lock = OnceLock::new();
    let _ = lock.set(hash);
    lock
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
        let Some(hash) = known_hash.or_else(|| node.cached_hash.get().copied()) else {
            continue;
        };
        on_collapse(hash, node);
        match &node.body {
            NodeBody::Branch(children) => {
                for child in children.iter().flatten() {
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
