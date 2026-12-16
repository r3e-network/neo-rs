//! Trie node deletion helpers.

use super::*;

impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    pub(super) fn try_delete_node(
        cache: &mut MptCache<S>,
        full_state: bool,
        profile: Option<&MptProfile>,
        node: &mut Node,
        path: &[u8],
    ) -> MptResult<bool> {
        Self::try_delete_node_inner(cache, full_state, profile, node, path, 0)
    }

    pub(super) fn try_delete_node_inner(
        cache: &mut MptCache<S>,
        full_state: bool,
        profile: Option<&MptProfile>,
        node: &mut Node,
        path: &[u8],
        depth: usize,
    ) -> MptResult<bool> {
        if depth > MAX_MPT_DEPTH {
            return Err(MptError::invalid("MPT delete depth limit exceeded"));
        }
        match node.node_type {
            NodeType::LeafNode => {
                if path.is_empty() {
                    if !node.is_dirty() && !full_state {
                        let old_hash = node.try_hash_profiled(profile)?;
                        cache.delete_node(old_hash)?;
                    }
                    *node = Node::new();
                    return Ok(true);
                }
                Ok(false)
            }
            NodeType::ExtensionNode => {
                if path.starts_with(node.key()) {
                    let consumed = node.key().len();
                    let old_hash = if !node.is_dirty() && !full_state {
                        Some(node.try_hash_profiled(profile)?)
                    } else {
                        None
                    };
                    let result = {
                        let next = node
                            .get_next_mut()
                            .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                        Self::try_delete_node_inner(
                            cache,
                            full_state,
                            profile,
                            next,
                            &path[consumed..],
                            depth + 1,
                        )?
                    };
                    if !result {
                        return Ok(false);
                    }
                    if let Some(old_hash) = old_hash {
                        cache.delete_node(old_hash)?;
                    }

                    // Check if next is now empty
                    let next_is_empty = node.next().is_none_or(|n| n.is_empty());
                    if next_is_empty {
                        let next = node.take_next().unwrap_or_default();
                        *node = next;
                        return Ok(true);
                    }

                    // Check if next is now an extension node - merge them
                    let should_merge = node
                        .next()
                        .is_some_and(|n| n.node_type == NodeType::ExtensionNode);

                    if should_merge {
                        let mut next_node = node.take_next().ok_or_else(|| {
                            MptError::invalid("extension node missing child during take")
                        })?;
                        if !next_node.is_dirty() && !full_state {
                            let child_hash = next_node.try_hash_profiled(profile)?;
                            cache.delete_node(child_hash)?;
                        }
                        let next_key = next_node.take_key();
                        let next_next = next_node.take_next_arc();
                        if let Some(key) = node.key_mut() {
                            key.extend_from_slice(&next_key);
                        }
                        node.set_next_arc(next_next);
                    }

                    node.set_dirty();
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            NodeType::BranchNode => {
                let target_index = if path.is_empty() {
                    BRANCH_VALUE_INDEX
                } else {
                    path[0] as usize
                };
                if node.child(target_index).is_none() {
                    return Ok(false);
                }
                let old_hash = if !node.is_dirty() && !full_state {
                    Some(node.try_hash_profiled(profile)?)
                } else {
                    None
                };
                let result = if path.is_empty() {
                    let child = node
                        .get_child_mut(BRANCH_VALUE_INDEX)
                        .ok_or_else(|| MptError::invalid("branch node missing value child"))?;
                    Self::try_delete_node_inner(cache, full_state, profile, child, path, depth + 1)?
                } else {
                    let child = node
                        .get_child_mut(target_index)
                        .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                    Self::try_delete_node_inner(
                        cache,
                        full_state,
                        profile,
                        child,
                        &path[1..],
                        depth + 1,
                    )?
                };
                if !result {
                    return Ok(false);
                }
                if let Some(old_hash) = old_hash {
                    cache.delete_node(old_hash)?;
                }
                if node.child(target_index).is_some_and(|c| c.is_empty()) {
                    node.clear_child(target_index);
                }

                // Collect non-empty child indexes
                let mut indexes = Vec::with_capacity(2);
                for (i, slot) in node.children().iter().enumerate() {
                    if slot.as_ref().is_some_and(|c| !c.is_empty()) {
                        indexes.push(i as u8);
                        if indexes.len() > 1 {
                            break; // Early exit if more than one child
                        }
                    }
                }

                if indexes.len() > 1 {
                    node.set_dirty();
                    return Ok(true);
                }

                let last_index = indexes.first().copied().unwrap_or(BRANCH_VALUE_INDEX as u8);
                let Some(last_child_arc) = node.children()[last_index as usize].as_ref().cloned()
                else {
                    *node = Node::new();
                    return Ok(true);
                };

                if last_index as usize == BRANCH_VALUE_INDEX {
                    // Only value remains - extract it
                    let last_child = match Arc::try_unwrap(last_child_arc) {
                        Ok(node) => node,
                        Err(arc) => (*arc).clone(),
                    };
                    *node = last_child;
                    return Ok(true);
                }

                // Resolve hash node if necessary
                let mut last_child = if last_child_arc.node_type == NodeType::HashNode {
                    let resolved =
                        cache.resolve_node(&last_child_arc.hash())?.ok_or_else(|| {
                            MptError::storage("unable to resolve hash during trie delete")
                        })?;
                    if resolved.node_type == NodeType::HashNode {
                        return Err(MptError::invalid(
                            "hash node resolved to another hash node during trie delete",
                        ));
                    }
                    resolved
                } else {
                    match Arc::try_unwrap(last_child_arc) {
                        Ok(node) => node,
                        Err(arc) => (*arc).clone(),
                    }
                };

                if last_child.node_type == NodeType::ExtensionNode {
                    if !last_child.is_dirty() && !full_state {
                        let child_hash = last_child.try_hash_profiled(profile)?;
                        cache.delete_node(child_hash)?;
                    }
                    let mut key = Vec::with_capacity(1 + last_child.key().len());
                    key.push(last_index);
                    key.extend_from_slice(last_child.key());
                    last_child.set_key(key);
                    last_child.set_dirty();
                    *node = last_child;
                    Ok(true)
                } else {
                    let ext = Node::new_extension(vec![last_index], last_child)?;
                    *node = ext;
                    Ok(true)
                }
            }
            NodeType::Empty => Ok(false),
            NodeType::HashNode => {
                let resolved = cache.resolve_node(&node.hash())?.ok_or_else(|| {
                    MptError::storage("unable to resolve hash during trie delete")
                })?;
                if resolved.node_type == NodeType::HashNode {
                    return Err(MptError::invalid(
                        "hash node resolved to another hash node during trie delete",
                    ));
                }
                *node = resolved;
                Self::try_delete_node_inner(cache, full_state, profile, node, path, depth + 1)
            }
        }
    }
}
