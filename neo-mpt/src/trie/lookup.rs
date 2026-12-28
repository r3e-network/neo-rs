use super::*;

const MAX_MPT_DEPTH: usize = MAX_KEY_LENGTH * 2 + 4;

impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    /// Retrieves the value associated with the supplied key (if present).
    pub fn get(&mut self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        let mut path_buf = [0u8; MAX_KEY_LENGTH];
        let path = Self::encode_lookup_key_into(key, &mut path_buf)?;
        if let Some(found) = Self::try_get_readonly(&self.root, path)? {
            return Ok(found);
        }
        Self::try_get_node(&mut self.cache, self.full_state, &mut self.root, path)
    }

    /// Zero-mutation traversal over already-resolved nodes using `&Node` borrows
    /// (avoiding `Arc::make_mut` atomic checks on every branch/extension level)
    /// while keeping contiguous slice `starts_with` SIMD comparison.
    /// Returns `Ok(None)` only when an unresolved `HashNode` is reached.
    fn try_get_readonly(mut node: &Node, mut path: &[u8]) -> MptResult<Option<Option<Vec<u8>>>> {
        const MAX_TRAVERSAL_STEPS: usize = MAX_KEY_LENGTH * 2 + 4;
        let mut steps = 0usize;

        loop {
            steps += 1;
            if steps > MAX_TRAVERSAL_STEPS {
                return Err(MptError::invalid("MPT lookup step limit exceeded"));
            }

            match node.node_type {
                NodeType::LeafNode => {
                    return Ok(Some(path.is_empty().then(|| node.value().to_vec())));
                }
                NodeType::Empty => return Ok(Some(None)),
                NodeType::HashNode => return Ok(None),
                NodeType::BranchNode => {
                    let index = if path.is_empty() {
                        BRANCH_VALUE_INDEX
                    } else {
                        let idx = path[0] as usize;
                        path = &path[1..];
                        idx
                    };
                    let Some(child) = node.child(index) else {
                        return Ok(Some(None));
                    };
                    node = child;
                }
                NodeType::ExtensionNode => {
                    let ext_key = node.key();
                    if path.starts_with(ext_key) {
                        path = &path[ext_key.len()..];
                        node = node
                            .next()
                            .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    } else {
                        return Ok(Some(None));
                    }
                }
            }
        }
    }

    /// Retrieves the value associated with the key, returning an error if it does not exist.
    pub fn get_required(&mut self, key: &[u8]) -> MptResult<Vec<u8>> {
        match self.get(key)? {
            Some(value) => Ok(value),
            None => Err(MptError::key("requested key not present in trie")),
        }
    }

    /// Convenience alias matching the C# `TryGetValue` pattern.
    pub fn try_get_value(&mut self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        self.get(key)
    }

    fn try_get_node(
        cache: &mut MptCache<S>,
        _full_state: bool,
        mut node: &mut Node,
        mut path: &[u8],
    ) -> MptResult<Option<Vec<u8>>> {
        const MAX_TRAVERSAL_STEPS: usize = MAX_KEY_LENGTH * 2 + 4;
        let mut steps = 0usize;

        loop {
            steps += 1;
            if steps > MAX_TRAVERSAL_STEPS {
                return Err(MptError::invalid("MPT lookup step limit exceeded"));
            }

            match node.node_type {
                NodeType::LeafNode => {
                    return Ok(path.is_empty().then(|| node.value().to_vec()));
                }
                NodeType::Empty => return Ok(None),
                NodeType::HashNode => {
                    let resolved = cache.resolve_node(&node.hash())?.ok_or_else(|| {
                        MptError::storage("unable to resolve hash during trie get")
                    })?;
                    if resolved.node_type == NodeType::HashNode {
                        return Err(MptError::invalid(
                            "hash node resolved to another hash node during trie get",
                        ));
                    }
                    *node = resolved;
                }
                NodeType::BranchNode => {
                    let index = if path.is_empty() {
                        BRANCH_VALUE_INDEX
                    } else {
                        let idx = path[0] as usize;
                        path = &path[1..];
                        idx
                    };
                    if node.child(index).is_none() {
                        return Ok(None);
                    }
                    node = node.get_child_mut(index).ok_or_else(|| {
                        MptError::invalid("branch node child index out of bounds")
                    })?;
                }
                NodeType::ExtensionNode => {
                    if path.starts_with(node.key()) {
                        let consumed = node.key().len();
                        path = &path[consumed..];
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

    pub(super) fn seek_node(
        cache: &mut MptCache<S>,
        node: &mut Node,
        path: &[u8],
    ) -> MptResult<(Vec<u8>, Option<Node>)> {
        Self::seek_node_inner(cache, node, path, 0)
    }

    fn seek_node_inner(
        cache: &mut MptCache<S>,
        node: &mut Node,
        path: &[u8],
        depth: usize,
    ) -> MptResult<(Vec<u8>, Option<Node>)> {
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("MPT seek depth limit exceeded"));
        }
        match node.node_type {
            NodeType::LeafNode => {
                if path.is_empty() {
                    Ok((Vec::new(), Some(node.clone())))
                } else {
                    Ok((Vec::new(), None))
                }
            }
            NodeType::Empty => Ok((Vec::new(), None)),
            NodeType::HashNode => {
                let resolved = cache
                    .resolve_node(&node.hash())?
                    .ok_or_else(|| MptError::storage("unable to resolve hash during trie seek"))?;
                if resolved.node_type == NodeType::HashNode {
                    return Err(MptError::invalid(
                        "hash node resolved to another hash node during trie seek",
                    ));
                }
                *node = resolved;
                Self::seek_node_inner(cache, node, path, depth + 1)
            }
            NodeType::BranchNode => {
                if path.is_empty() {
                    Ok((Vec::new(), Some(node.clone())))
                } else {
                    let nibble = path[0];
                    if node.child(nibble as usize).is_none() {
                        return Ok((Vec::new(), None));
                    }
                    let child = node
                        .get_child_mut(nibble as usize)
                        .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                    let (mut suffix, start) =
                        Self::seek_node_inner(cache, child, &path[1..], depth + 1)?;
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
                if path.is_empty() {
                    let start = node.next().map(|n| (**n).clone());
                    return Ok((node.key().to_vec(), start));
                }
                if path.starts_with(node.key()) {
                    let consumed = node.key().len();
                    let next = node
                        .get_next_mut()
                        .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    let (mut suffix, start) =
                        Self::seek_node_inner(cache, next, &path[consumed..], depth + 1)?;
                    if start.is_none() {
                        return Ok((Vec::new(), None));
                    }
                    let key = node.key();
                    let mut result = Vec::with_capacity(key.len() + suffix.len());
                    result.extend_from_slice(key);
                    result.append(&mut suffix);
                    Ok((result, start))
                } else if node.key().starts_with(path) {
                    let start = node.next().map(|n| (**n).clone());
                    Ok((node.key().to_vec(), start))
                } else {
                    Ok((Vec::new(), None))
                }
            }
        }
    }

    pub(super) fn traverse(
        cache: &mut MptCache<S>,
        node: Option<Node>,
        path: Vec<u8>,
        from: &[u8],
        offset: usize,
        max_results: Option<usize>,
        results: &mut Vec<TrieEntry>,
    ) -> MptResult<()> {
        Self::traverse_inner(cache, node, path, from, offset, max_results, results, 0)
    }

    #[allow(clippy::too_many_arguments)]
    fn traverse_inner(
        cache: &mut MptCache<S>,
        node: Option<Node>,
        path: Vec<u8>,
        from: &[u8],
        offset: usize,
        max_results: Option<usize>,
        results: &mut Vec<TrieEntry>,
        depth: usize,
    ) -> MptResult<()> {
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("MPT traverse depth limit exceeded"));
        }
        if max_results.is_some_and(|limit| results.len() >= limit) {
            return Ok(());
        }
        let Some(node) = node else {
            return Ok(());
        };
        match node.node_type {
            NodeType::LeafNode => {
                if from.len() <= offset && path != from {
                    let key = Self::from_nibbles(&path)?;
                    results.push(TrieEntry {
                        key,
                        value: node.take_value(),
                    });
                }
            }
            NodeType::Empty => {}
            NodeType::HashNode => {
                let resolved = cache
                    .resolve_node(&node.hash())?
                    .ok_or_else(|| MptError::storage("unable to resolve hash during trie find"))?;
                if resolved.node_type == NodeType::HashNode {
                    return Err(MptError::invalid(
                        "hash node resolved to another hash node during trie find",
                    ));
                }
                Self::traverse_inner(
                    cache,
                    Some(resolved),
                    path,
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
                            // Below: the whole subtree; equal: next byte;
                            // greater: skip the subtree.
                            Ordering::Less => from.len(),
                            Ordering::Equal => offset + 1,
                            Ordering::Greater => continue,
                        };
                        let Some(child_arc) = child_slot.as_ref() else {
                            continue;
                        };
                        let mut new_path = path.clone();
                        new_path.push(nibble);
                        let child = child_arc.as_ref().clone();
                        Self::traverse_inner(
                            cache,
                            Some(child),
                            new_path,
                            from,
                            next_offset,
                            max_results,
                            results,
                            depth + 1,
                        )?;
                    }
                } else {
                    if let Some(child_arc) = children[BRANCH_VALUE_INDEX].as_ref() {
                        let child = child_arc.as_ref().clone();
                        Self::traverse_inner(
                            cache,
                            Some(child),
                            path.clone(),
                            from,
                            offset,
                            max_results,
                            results,
                            depth + 1,
                        )?;
                    }
                    for (i, child_slot) in children.iter().enumerate().take(BRANCH_CHILD_COUNT - 1)
                    {
                        if max_results.is_some_and(|limit| results.len() >= limit) {
                            break;
                        }
                        let Some(child_arc) = child_slot.as_ref() else {
                            continue;
                        };
                        let mut new_path = path.clone();
                        new_path.push(i as u8);
                        let child = child_arc.as_ref().clone();
                        Self::traverse_inner(
                            cache,
                            Some(child),
                            new_path,
                            from,
                            offset,
                            max_results,
                            results,
                            depth + 1,
                        )?;
                    }
                }
            }
            NodeType::ExtensionNode => {
                let ext_key = node.key();
                let mut new_path = path;
                new_path.extend_from_slice(ext_key);
                if offset < from.len() && from[offset..].starts_with(ext_key) {
                    let child = node.next().map(|n| (**n).clone());
                    Self::traverse_inner(
                        cache,
                        child,
                        new_path,
                        from,
                        offset + ext_key.len(),
                        max_results,
                        results,
                        depth + 1,
                    )?;
                } else if from.len() <= offset || ext_key.cmp(&from[offset..]) == Ordering::Greater
                {
                    let child = node.next().map(|n| (**n).clone());
                    Self::traverse_inner(
                        cache,
                        child,
                        new_path,
                        from,
                        from.len(),
                        max_results,
                        results,
                        depth + 1,
                    )?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod seek_tests {
    use super::*;
    use crate::MemorySnapshot;

    #[test]
    fn test_ext_seek_miss_empty_path() {
        let store = MemorySnapshot::new();
        let mut trie = Trie::new(std::sync::Arc::new(store), None, true);
        trie.put(b"abcd", b"1").unwrap();
        trie.put(b"abce", b"2").unwrap();
        trie.commit().unwrap();
        let path = [0x06, 0x01, 0x06, 0x02, 0x06, 0x03, 0x06, 0x0f];
        let (resolved, start) = Trie::seek_node(&mut trie.cache, &mut trie.root, &path).unwrap();
        assert!(start.is_none());
        assert!(resolved.is_empty());
    }
}
