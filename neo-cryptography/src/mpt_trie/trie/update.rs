use super::*;

mod delete;
/// Minimum number of dirty nodes before dirty-subtree hashing is spread over
/// the rayon pool. A typical per-block change set dirties a few dozen nodes
/// (one hash each), which is cheaper to hash on the calling thread than the
/// cost of waking pool threads; larger updates keep the parallel scheduling.
pub(crate) const PARALLEL_HASH_MIN_DIRTY_NODES: usize = 128;
const MAX_MPT_DEPTH: usize = MAX_KEY_LENGTH * 2 + 4;

impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    /// Flushes all in-memory dirty nodes into the underlying [`MptCache`].
    pub fn flush_dirty(&mut self) -> MptResult<()> {
        self.flush_dirty_with_parallelism(true)
    }

    fn flush_dirty_with_parallelism(&mut self, parallel_hash: bool) -> MptResult<()> {
        if !self.root.is_dirty() {
            return Ok(());
        }
        if parallel_hash
            && Self::count_dirty_nodes_up_to(&self.root, PARALLEL_HASH_MIN_DIRTY_NODES)
                >= PARALLEL_HASH_MIN_DIRTY_NODES
        {
            Self::parallel_hash_subtrees(&self.root, self.profile.as_deref())?;
            let _ =
                Self::flush_dirty_node(&mut self.cache, &mut self.root, self.profile.as_deref())?;
        } else {
            let _hash_timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Hash);
            let _ =
                Self::flush_dirty_node(&mut self.cache, &mut self.root, self.profile.as_deref())?;
        }
        Ok(())
    }

    /// Counts the dirty nodes reachable from `node`, stopping once `limit` is reached.
    pub(super) fn count_dirty_nodes_up_to(node: &Node, limit: usize) -> usize {
        if !node.is_dirty() || limit == 0 {
            return 0;
        }
        let mut count = 1;
        if count >= limit {
            return count;
        }
        match node.node_type {
            NodeType::ExtensionNode => {
                if let Some(next) = node.next() {
                    count += Self::count_dirty_nodes_up_to(next, limit - count);
                }
            }
            NodeType::BranchNode => {
                for child in node.children() {
                    if count >= limit {
                        break;
                    }
                    count += Self::count_dirty_nodes_up_to(child, limit - count);
                }
            }
            _ => {}
        }
        count
    }

    /// Commits pending cache changes to the underlying store.
    ///
    /// # Security Note
    /// In debug builds, this performs post-commit verification to ensure the
    /// in-memory root hash matches the persisted state. This catches partial
    /// commit failures that could lead to consensus divergence.
    pub fn commit(&mut self) -> MptResult<()> {
        self.commit_with_parallelism(true)
    }

    /// Commits with explicit control over dirty-subtree hash scheduling.
    /// The resulting nodes and root are identical; updates below
    /// `PARALLEL_HASH_MIN_DIRTY_NODES` dirty nodes are hashed serially even
    /// when `parallel_hash` is set.
    pub fn commit_with_parallelism(&mut self, parallel_hash: bool) -> MptResult<()> {
        let profile = self.profile.clone();
        let _timer = MptProfileTimer::new(profile.as_deref(), MptProfileStage::Commit);
        self.flush_dirty_with_parallelism(parallel_hash)?;

        #[cfg(debug_assertions)]
        let expected_root = self.root_hash();

        self.cache.commit()?;

        #[cfg(debug_assertions)]
        {
            // Post-commit verification: ensure root hash consistency
            let actual_root = self.root_hash();
            if expected_root != actual_root {
                return Err(MptError::invalid(
                    "root hash mismatch after commit - cache/store inconsistency detected",
                ));
            }
        }

        Ok(())
    }

    /// Batch-prefetches cold `HashNode` ancestors along the supplied storage keys
    /// wave by wave using `MptStoreSnapshot::try_multi_get_nodes`.
    ///
    /// Invalid or unresolvable paths are silently skipped here so subsequent
    /// `put`/`delete` calls report the exact canonical error.
    pub fn prefetch_paths(&mut self, keys: &[&[u8]]) -> MptResult<()> {
        if keys.len() < 2 || self.root.is_empty() {
            return Ok(());
        }

        let mut total_nibbles = 0usize;
        for &key in keys {
            if !key.is_empty() && key.len().saturating_mul(2) <= MAX_KEY_LENGTH {
                total_nibbles += key.len() * 2;
            }
        }
        if total_nibbles == 0 {
            return Ok(());
        }
        let mut path_arena = Vec::with_capacity(total_nibbles);
        let mut path_ranges = Vec::with_capacity(keys.len());
        for &key in keys {
            let nibble_len = key.len().saturating_mul(2);
            if !key.is_empty() && nibble_len <= MAX_KEY_LENGTH {
                let start = path_arena.len();
                for &byte in key {
                    path_arena.push(byte >> 4);
                    path_arena.push(byte & 0x0F);
                }
                path_ranges.push((start, path_arena.len()));
            }
        }
        if path_ranges.len() < 2 {
            return Ok(());
        }

        let mut frontier = Vec::new();
        let mut active: Vec<usize> = (0..path_ranges.len()).collect();
        for _ in 0..MAX_KEY_LENGTH {
            frontier.clear();
            active.retain(|&idx| {
                let (start, end) = path_ranges[idx];
                Self::collect_frontier_hash(&self.root, &path_arena[start..end], &mut frontier)
            });
            if frontier.is_empty() {
                break;
            }

            let prefetched = self
                .cache
                .prefetch_nodes(&frontier, self.profile.as_deref())?;
            let mut resolved_any = false;
            for &idx in &active {
                let (start, end) = path_ranges[idx];
                if Self::resolve_frontier_hash(
                    &mut self.cache,
                    &mut self.root,
                    &path_arena[start..end],
                )? {
                    resolved_any = true;
                }
            }
            if !resolved_any && prefetched == 0 {
                break;
            }
        }
        Ok(())
    }

    fn collect_frontier_hash(node: &Node, path: &[u8], out: &mut Vec<UInt256>) -> bool {
        match node.node_type {
            NodeType::HashNode => {
                out.push(node.hash());
                true
            }
            NodeType::BranchNode => {
                let child_idx = if path.is_empty() {
                    BRANCH_VALUE_INDEX
                } else {
                    path[0] as usize
                };
                node.children().get(child_idx).is_some_and(|child| {
                    let next_path = if path.is_empty() { path } else { &path[1..] };
                    Self::collect_frontier_hash(child, next_path, out)
                })
            }
            NodeType::ExtensionNode => {
                let ext_key = node.key();
                path.starts_with(ext_key)
                    && node.next().is_some_and(|next| {
                        Self::collect_frontier_hash(next, &path[ext_key.len()..], out)
                    })
            }
            NodeType::LeafNode | NodeType::Empty => false,
        }
    }

    fn resolve_frontier_hash(
        cache: &mut MptCache<S>,
        node: &mut Node,
        path: &[u8],
    ) -> MptResult<bool> {
        match node.node_type {
            NodeType::HashNode => {
                if let Some(resolved) = cache.resolve_node(&node.hash())? {
                    *node = resolved;
                    return Ok(true);
                }
                Ok(false)
            }
            NodeType::BranchNode => {
                let child_idx = if path.is_empty() {
                    BRANCH_VALUE_INDEX
                } else {
                    path[0] as usize
                };
                let next_path = if path.is_empty() { path } else { &path[1..] };
                if node
                    .children()
                    .get(child_idx)
                    .is_none_or(|c| matches!(c.node_type, NodeType::Empty | NodeType::LeafNode))
                {
                    return Ok(false);
                }
                let child = node
                    .get_child_mut(child_idx)
                    .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                Self::resolve_frontier_hash(cache, child, next_path)
            }
            NodeType::ExtensionNode => {
                let ext_key = node.key();
                if !path.starts_with(ext_key) {
                    return Ok(false);
                }
                let consumed = ext_key.len();
                if node
                    .next()
                    .is_none_or(|n| matches!(n.node_type, NodeType::Empty | NodeType::LeafNode))
                {
                    return Ok(false);
                }
                let next = node
                    .get_next_mut()
                    .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                Self::resolve_frontier_hash(cache, next, &path[consumed..])
            }
            NodeType::LeafNode | NodeType::Empty => Ok(false),
        }
    }

    /// Inserts or updates the value stored under `key` without cloning `value`.
    pub fn put_owned(&mut self, key: &[u8], value: Vec<u8>) -> MptResult<()> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Update);
        let mut path_buf = [0u8; MAX_KEY_LENGTH];
        let path = Self::encode_lookup_key_into(key, &mut path_buf)?;
        Self::ensure_value_length(&value)?;
        let leaf = Node::new_leaf(value);
        Self::put_internal(
            &mut self.cache,
            self.full_state,
            self.profile.as_deref(),
            &mut self.root,
            path,
            leaf,
        )
    }

    /// Inserts or updates the value stored under `key`.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> MptResult<()> {
        self.put_owned(key, value.to_vec())
    }

    /// Deletes the entry stored under `key`. Returns `true` if an entry was removed.
    pub fn delete(&mut self, key: &[u8]) -> MptResult<bool> {
        let _timer = MptProfileTimer::new(self.profile.as_deref(), MptProfileStage::Update);
        let mut path_buf = [0u8; MAX_KEY_LENGTH];
        let path = Self::encode_lookup_key_into(key, &mut path_buf)?;
        Self::try_delete_node(
            &mut self.cache,
            self.full_state,
            self.profile.as_deref(),
            &mut self.root,
            path,
        )
    }

    pub(super) fn serial_hash_subtrees(node: &Node, profile: Option<&MptProfile>) -> MptResult<()> {
        let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash);
        Self::serial_hash_subtrees_depth(node, profile)
    }

    fn serial_hash_subtrees_depth(node: &Node, profile: Option<&MptProfile>) -> MptResult<()> {
        if !node.is_dirty() {
            return Ok(());
        }
        match node.node_type {
            NodeType::ExtensionNode => {
                if let Some(next) = node.next() {
                    Self::serial_hash_subtrees_depth(next, profile)?;
                }
            }
            NodeType::BranchNode => {
                for child in node.children() {
                    if child.is_dirty() {
                        Self::serial_hash_subtrees_depth(child, profile)?;
                    }
                }
            }
            _ => {}
        }
        let _ = node.try_hash_profiled(profile)?;
        Ok(())
    }

    pub(super) fn parallel_hash_subtrees(
        node: &Node,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash);
        Self::parallel_hash_subtrees_depth(node, 0, profile)
    }

    fn parallel_hash_subtrees_depth(
        node: &Node,
        fanout_depth: usize,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        if !node.is_dirty() {
            return Ok(());
        }
        match node.node_type {
            NodeType::ExtensionNode => {
                if let Some(next) = node.next() {
                    Self::parallel_hash_subtrees_depth(next, fanout_depth, profile)?;
                }
                let _ = node.try_hash_profiled(profile)?;
                Ok(())
            }
            NodeType::BranchNode if fanout_depth < 2 => {
                let children = node.children();
                let dirty_count = children.iter().filter(|c| c.is_dirty()).count();
                if dirty_count >= 2 {
                    use rayon::prelude::*;
                    children
                        .par_iter()
                        .filter(|c| c.is_dirty())
                        .try_for_each(|child| {
                            Self::parallel_hash_subtrees_depth(child, fanout_depth + 1, profile)
                        })?;
                } else {
                    for child in children {
                        if child.is_dirty() {
                            Self::parallel_hash_subtrees_depth(child, fanout_depth, profile)?;
                        }
                    }
                }
                let _ = node.try_hash_profiled(profile)?;
                Ok(())
            }
            _ => {
                let _ = node.try_hash_profiled(profile)?;
                Ok(())
            }
        }
    }

    fn cache_flushed_node(
        cache: &mut MptCache<S>,
        node: &mut Node,
        known_absent_in_store: bool,
    ) -> MptResult<bool> {
        if cache.use_fast_full_state_commit() {
            node.clear_dirty();
            let hash = node.try_hash_mut_profiled(None)?;
            if !cache.has_entry(&hash) {
                return cache.stage_fast_full_state_node_encoded(hash, node);
            }
        }
        let preimage = node.take_hash_preimage_mut();
        node.clear_dirty();
        let mut cached = node.clone();
        if let Some(preimage) = preimage {
            cached.set_hash_preimage_mut(preimage);
        }
        cache.put_node_with_hint(cached, known_absent_in_store)
    }

    fn flush_dirty_node(
        cache: &mut MptCache<S>,
        node: &mut Node,
        profile: Option<&MptProfile>,
    ) -> MptResult<bool> {
        if !node.is_dirty() {
            return Ok(false);
        }
        match node.node_type {
            NodeType::Empty | NodeType::HashNode => {
                node.clear_dirty();
                Ok(false)
            }
            NodeType::LeafNode => {
                let _ = node.try_hash_mut_profiled(profile)?;
                Self::cache_flushed_node(cache, node, false)
            }
            NodeType::ExtensionNode => {
                let mut child_absent = false;
                if node.next().is_some_and(|next| next.is_dirty())
                    && let Some(next) = node.get_next_mut()
                {
                    child_absent = Self::flush_dirty_node(cache, next, profile)?;
                }
                let _ = node.try_hash_mut_profiled(profile)?;
                Self::cache_flushed_node(cache, node, child_absent)
            }
            NodeType::BranchNode => {
                let mut any_child_absent = false;
                if let Some(children) = node.children_mut() {
                    for child_arc in children.iter_mut() {
                        if child_arc.is_dirty() {
                            let child = Arc::make_mut(child_arc);
                            if Self::flush_dirty_node(cache, child, profile)? {
                                any_child_absent = true;
                            }
                        }
                    }
                }
                let _ = node.try_hash_mut_profiled(profile)?;
                Self::cache_flushed_node(cache, node, any_child_absent)
            }
        }
    }

    fn put_internal(
        cache: &mut MptCache<S>,
        full_state: bool,
        profile: Option<&MptProfile>,
        node: &mut Node,
        path: &[u8],
        val: Node,
    ) -> MptResult<()> {
        Self::put_internal_inner(cache, full_state, profile, node, path, val, 0)
    }

    #[allow(clippy::too_many_arguments)]
    fn put_internal_inner(
        cache: &mut MptCache<S>,
        full_state: bool,
        profile: Option<&MptProfile>,
        node: &mut Node,
        path: &[u8],
        val: Node,
        depth: usize,
    ) -> MptResult<()> {
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("MPT put depth limit exceeded"));
        }
        match node.node_type {
            NodeType::LeafNode => {
                if path.is_empty() {
                    if !node.is_dirty() && !full_state {
                        let old_hash = node.try_hash_profiled(profile)?;
                        cache.delete_node(old_hash)?;
                    }
                    *node = val;
                    return Ok(());
                }
                let mut branch = Node::new_branch();
                let old_leaf = std::mem::take(node);
                branch.set_child(BRANCH_VALUE_INDEX, old_leaf);
                let index = path[0] as usize;

                // Use get_child_mut for copy-on-write semantics
                let child = branch
                    .get_child_mut(index)
                    .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                Self::put_internal_inner(
                    cache,
                    full_state,
                    profile,
                    child,
                    &path[1..],
                    val,
                    depth + 1,
                )?;

                *node = branch;
            }
            NodeType::ExtensionNode => {
                if path.starts_with(node.key()) {
                    let consumed = node.key().len();
                    let old_hash = if !node.is_dirty() && !full_state {
                        Some(node.try_hash_profiled(profile)?)
                    } else {
                        None
                    };

                    // Use get_next_mut for copy-on-write semantics
                    let next = node
                        .get_next_mut()
                        .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    Self::put_internal_inner(
                        cache,
                        full_state,
                        profile,
                        next,
                        &path[consumed..],
                        val,
                        depth + 1,
                    )?;

                    if let Some(old_hash) = old_hash {
                        cache.delete_node(old_hash)?;
                    }
                    node.set_dirty();
                    return Ok(());
                }

                let prefix_len = Self::common_prefix_len(node.key(), path);
                if !node.is_dirty() && !full_state {
                    let old_hash = node.try_hash_profiled(profile)?;
                    cache.delete_node(old_hash)?;
                }

                let mut original_key = node.take_key();
                let key_remain = &original_key[prefix_len..];
                let path_remain = &path[prefix_len..];

                let mut child_branch = Node::new_branch();
                let next_node = node
                    .take_next()
                    .ok_or_else(|| MptError::invalid("extension node missing child"))?;

                if key_remain.len() == 1 {
                    child_branch.set_child(key_remain[0] as usize, next_node);
                } else {
                    let ext_child = Node::new_extension(key_remain[1..].to_vec(), next_node)?;
                    child_branch.set_child(key_remain[0] as usize, ext_child);
                }

                if path_remain.is_empty() {
                    let mut value_child = Node::new();
                    Self::put_internal_inner(
                        cache,
                        full_state,
                        profile,
                        &mut value_child,
                        &[],
                        val,
                        depth + 1,
                    )?;
                    child_branch.set_child(BRANCH_VALUE_INDEX, value_child);
                } else {
                    let mut value_child = Node::new();
                    Self::put_internal_inner(
                        cache,
                        full_state,
                        profile,
                        &mut value_child,
                        &path_remain[1..],
                        val,
                        depth + 1,
                    )?;
                    child_branch.set_child(path_remain[0] as usize, value_child);
                }

                if prefix_len == 0 {
                    *node = child_branch;
                } else {
                    original_key.truncate(prefix_len);
                    let ext = Node::new_extension(original_key, child_branch)?;
                    *node = ext;
                }
            }
            NodeType::BranchNode => {
                let old_hash = if !node.is_dirty() && !full_state {
                    Some(node.try_hash_profiled(profile)?)
                } else {
                    None
                };
                if path.is_empty() {
                    let child = node
                        .get_child_mut(BRANCH_VALUE_INDEX)
                        .ok_or_else(|| MptError::invalid("branch node missing value child"))?;
                    Self::put_internal_inner(
                        cache,
                        full_state,
                        profile,
                        child,
                        path,
                        val,
                        depth + 1,
                    )?;
                } else {
                    let index = path[0] as usize;
                    let child = node
                        .get_child_mut(index)
                        .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                    Self::put_internal_inner(
                        cache,
                        full_state,
                        profile,
                        child,
                        &path[1..],
                        val,
                        depth + 1,
                    )?;
                }
                if let Some(old_hash) = old_hash {
                    cache.delete_node(old_hash)?;
                }
                node.set_dirty();
            }
            NodeType::Empty => {
                if path.is_empty() {
                    *node = val;
                } else {
                    // C# uses extension node to store the remaining path,
                    // pointing to the leaf which stores only the value.
                    let ext = Node::new_extension(path.to_vec(), val)?;
                    *node = ext;
                }
            }
            NodeType::HashNode => {
                let resolved = cache
                    .resolve_node(&node.hash())?
                    .ok_or_else(|| MptError::storage("unable to resolve hash during trie put"))?;
                if resolved.node_type == NodeType::HashNode {
                    return Err(MptError::invalid(
                        "hash node resolved to another hash node during trie put",
                    ));
                }
                *node = resolved;
                Self::put_internal_inner(cache, full_state, profile, node, path, val, depth + 1)?;
            }
        }
        Ok(())
    }
}
