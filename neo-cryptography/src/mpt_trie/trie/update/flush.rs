//! Dirty-subtree hashing, stack-buffer encoding, and fast full-state flushing helpers.

use super::*;
use crate::Crypto;
use neo_codec::serializable::helper::get_var_size_bytes;
use neo_codec::var_int::write_var_int;
use rayon::prelude::*;

impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    pub(in super::super) fn serial_hash_subtrees(
        node: &Node,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash);
        Self::serial_hash_subtrees_depth(node, profile)
    }

    pub(super) fn serial_hash_subtrees_depth(
        node: &Node,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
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
                for child in node.children().iter().flatten() {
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

    pub(in super::super) fn parallel_hash_subtrees(
        node: &Node,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash);
        let budget = rayon::current_num_threads().saturating_mul(4).max(8);
        Self::parallel_hash_subtrees_budget(node, budget, profile)
    }

    fn parallel_hash_subtrees_budget(
        node: &Node,
        split_budget: usize,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        if !node.is_dirty() {
            return Ok(());
        }
        match node.node_type {
            NodeType::ExtensionNode => {
                if let Some(next) = node.next() {
                    Self::parallel_hash_subtrees_budget(next, split_budget, profile)?;
                }
                let _ = node.try_hash_profiled(profile)?;
                Ok(())
            }
            NodeType::BranchNode => {
                let children = node.children();
                let mut dirty_count = 0usize;
                let mut non_leaf_dirty = 0usize;
                for child in children.iter().flatten() {
                    if child.is_dirty() {
                        dirty_count += 1;
                        if !matches!(child.node_type, NodeType::LeafNode) {
                            non_leaf_dirty += 1;
                        }
                    }
                }
                if dirty_count == 1 {
                    for child in children.iter().flatten() {
                        if child.is_dirty() {
                            Self::parallel_hash_subtrees_budget(child, split_budget, profile)?;
                            break;
                        }
                    }
                } else if dirty_count >= 2
                    && split_budget > 1
                    && (non_leaf_dirty >= 2 || dirty_count >= 4)
                {
                    let child_budget = (split_budget / dirty_count).max(1);
                    children
                        .par_iter()
                        .flatten()
                        .filter(|c| c.is_dirty())
                        .try_for_each(|child| {
                            Self::parallel_hash_subtrees_budget(child, child_budget, profile)
                        })?;
                } else if dirty_count > 0 {
                    for child in children.iter().flatten() {
                        if child.is_dirty() {
                            Self::serial_hash_subtrees_depth(child, profile)?;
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

    /// Fused single-pass bottom-up dirty-node hash and stack-buffer store encoding
    /// for full-state tries, eliminating triple traversal and per-node preimage `Vec`s.
    pub(super) fn flush_fast_full_state(
        root: &mut Node,
        parallel_hash: bool,
        profile: Option<&MptProfile>,
    ) -> MptResult<Vec<(UInt256, Vec<u8>)>> {
        if !root.is_dirty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(64);
        Self::flush_fast_full_state_into(root, parallel_hash, profile, &mut out)?;
        Ok(out)
    }

    /// Fused single-pass bottom-up dirty-node hash and stack-buffer store encoding
    /// into a caller-provided reusable output buffer.
    pub(super) fn flush_fast_full_state_into(
        root: &mut Node,
        parallel_hash: bool,
        profile: Option<&MptProfile>,
        out: &mut Vec<(UInt256, Vec<u8>)>,
    ) -> MptResult<()> {
        out.clear();
        if !root.is_dirty() {
            return Ok(());
        }
        let _hash_timer = MptProfileTimer::new(profile, MptProfileStage::Hash);
        let split_budget = if parallel_hash
            && Self::count_dirty_nodes_up_to(root, PARALLEL_HASH_MIN_DIRTY_NODES)
                >= PARALLEL_HASH_MIN_DIRTY_NODES
        {
            rayon::current_num_threads().saturating_mul(4).max(8)
        } else {
            0
        };
        let _ = Self::flush_fast_node(root, split_budget, profile, out)?;
        Ok(())
    }

    fn flush_fast_node(
        node: &mut Node,
        split_budget: usize,
        profile: Option<&MptProfile>,
        out: &mut Vec<(UInt256, Vec<u8>)>,
    ) -> MptResult<UInt256> {
        if !node.is_dirty() {
            if let Some(hash) = node.cached_hash_mut() {
                return Ok(hash);
            }
            return node.try_hash_mut_profiled(profile);
        }

        let hash = match node.node_type {
            NodeType::Empty => return Ok(UInt256::zero()),
            NodeType::HashNode => {
                node.clear_dirty();
                return node.cached_hash_mut().ok_or_else(|| {
                    MptError::invalid("hash node missing hash during fast full-state flush")
                });
            }
            NodeType::LeafNode => {
                let value = node.value();
                let mut encoded = Vec::with_capacity(1 + get_var_size_bytes(value) + 1);
                {
                    let _ser_timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    encoded.push(NodeType::LeafNode.to_byte());
                    write_var_int(value.len() as u64, &mut encoded);
                    encoded.extend_from_slice(value);
                }
                let hash_bytes = {
                    let _h_timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    Crypto::hash256(&encoded)
                };
                let hash = UInt256::from(hash_bytes);
                {
                    let _enc_timer = MptProfileTimer::new(profile, MptProfileStage::NodeEncode);
                    encoded.push(1u8);
                }
                node.set_cached_hash_mut(hash);
                node.clear_dirty();
                out.push((hash, encoded));
                return Ok(hash);
            }
            NodeType::ExtensionNode => {
                let child_hash = if let Some(next) = node.get_next_mut() {
                    if next.is_dirty() {
                        Self::flush_fast_node(next, split_budget, profile, out)?
                    } else if let Some(hash) = next.cached_hash_mut() {
                        hash
                    } else {
                        next.try_hash_mut_profiled(profile)?
                    }
                } else {
                    return Err(MptError::invalid(
                        "extension node without child during serialization",
                    ));
                };
                let key = node.key();
                let var_len = get_var_size_bytes(key);
                let needed = 1 + var_len + 1 + 32 + 1;
                // Encode the body directly into the final owned buffer so no
                // stack scratch is zero-filled and no second copy is needed.
                let mut encoded = Vec::with_capacity(needed);
                {
                    let _ser_timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    encoded.push(NodeType::ExtensionNode.to_byte());
                    write_var_int(key.len() as u64, &mut encoded);
                    encoded.extend_from_slice(key);
                    encoded.push(NodeType::HashNode.to_byte());
                    encoded.extend_from_slice(child_hash.as_ref());
                }
                let hash_bytes = {
                    let _h_timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    Crypto::hash256(&encoded)
                };
                let hash = UInt256::from(hash_bytes);
                {
                    let _enc_timer = MptProfileTimer::new(profile, MptProfileStage::NodeEncode);
                    encoded.push(1u8);
                }
                node.set_cached_hash_mut(hash);
                node.clear_dirty();
                out.push((hash, encoded));
                return Ok(hash);
            }
            NodeType::BranchNode => {
                let Some(children) = node.children_mut() else {
                    return Err(MptError::invalid("branch node payload mismatch"));
                };
                // The dirty-child scan only feeds the parallel split decision; serial
                // flushing (empty blocks and small subtrees) skips it entirely.
                let mut dirty_count = 0usize;
                let mut non_leaf_dirty = 0usize;
                if split_budget > 1 {
                    for slot in children.iter() {
                        if let Some(child) = slot.as_deref()
                            && child.is_dirty()
                        {
                            dirty_count += 1;
                            if !matches!(child.node_type, NodeType::LeafNode) {
                                non_leaf_dirty += 1;
                            }
                        }
                    }
                }

                if split_budget > 1 && dirty_count >= 2 && (non_leaf_dirty >= 2 || dirty_count >= 4)
                {
                    let child_budget = (split_budget / dirty_count).max(1);
                    let worker_results: Vec<MptResult<(Option<UInt256>, Vec<(UInt256, Vec<u8>)>)>> =
                        children
                            .par_iter_mut()
                            .map(|slot| {
                                let Some(child_arc) = slot.as_mut() else {
                                    return Ok((None, Vec::new()));
                                };
                                if child_arc.is_dirty() {
                                    let child = Arc::make_mut(child_arc);
                                    let mut local_out = Vec::new();
                                    let h = Self::flush_fast_node(
                                        child,
                                        child_budget,
                                        profile,
                                        &mut local_out,
                                    )?;
                                    Ok((Some(h), local_out))
                                } else if child_arc.is_empty() {
                                    Ok((None, Vec::new()))
                                } else {
                                    let h = match child_arc.node_type {
                                        NodeType::HashNode => child_arc.hash(),
                                        _ => child_arc.try_hash_profiled(profile)?,
                                    };
                                    Ok((Some(h), Vec::new()))
                                }
                            })
                            .collect();
                    let mut child_hashes: [Option<UInt256>; BRANCH_CHILD_COUNT] =
                        [None; BRANCH_CHILD_COUNT];
                    let mut non_empty = 0usize;
                    for (idx, res) in worker_results.into_iter().enumerate() {
                        let (h, local_out) = res?;
                        if h.is_some() {
                            non_empty += 1;
                        }
                        child_hashes[idx] = h;
                        if !local_out.is_empty() {
                            out.extend(local_out);
                        }
                    }
                    let body_len = 1 + non_empty * 33 + (BRANCH_CHILD_COUNT - non_empty);
                    // Encode directly into the final owned buffer with exact capacity.
                    let mut encoded = Vec::with_capacity(body_len + 1);
                    {
                        let _ser_timer =
                            MptProfileTimer::new(profile, MptProfileStage::Serialization);
                        encoded.push(NodeType::BranchNode.to_byte());
                        for slot_hash in &child_hashes {
                            if let Some(h) = slot_hash {
                                encoded.push(NodeType::HashNode.to_byte());
                                encoded.extend_from_slice(h.as_ref());
                            } else {
                                encoded.push(NodeType::Empty.to_byte());
                            }
                        }
                    }
                    debug_assert_eq!(encoded.len(), body_len);
                    let hash_bytes = {
                        let _h_timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                        Crypto::hash256(&encoded)
                    };
                    let hash = UInt256::from(hash_bytes);
                    {
                        let _enc_timer = MptProfileTimer::new(profile, MptProfileStage::NodeEncode);
                        encoded.push(1u8);
                    }
                    node.set_cached_hash_mut(hash);
                    node.clear_dirty();
                    out.push((hash, encoded));
                    hash
                } else {
                    // Serial path: encode the branch body directly into the final
                    // owned buffer with exact capacity, avoiding both the zero-filled
                    // stack scratch buffer and the extra copy. The non-empty child count
                    // is a cheap slot scan that runs before any child recursion.
                    let non_empty = children
                        .iter()
                        .filter(|slot| {
                            slot.as_ref()
                                .is_some_and(|child| child.is_dirty() || !child.is_empty())
                        })
                        .count();
                    let body_len = 1 + non_empty * 33 + (BRANCH_CHILD_COUNT - non_empty);
                    let mut encoded = Vec::with_capacity(body_len + 1);
                    {
                        let _ser_timer =
                            MptProfileTimer::new(profile, MptProfileStage::Serialization);
                        encoded.push(NodeType::BranchNode.to_byte());
                        for slot in children.iter_mut() {
                            let slot_hash = if let Some(child_arc) = slot.as_mut() {
                                if child_arc.is_dirty() {
                                    let child = Arc::make_mut(child_arc);
                                    Some(Self::flush_fast_node(child, split_budget, profile, out)?)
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
                            if let Some(h) = slot_hash {
                                encoded.push(NodeType::HashNode.to_byte());
                                encoded.extend_from_slice(h.as_ref());
                            } else {
                                encoded.push(NodeType::Empty.to_byte());
                            }
                        }
                    }
                    debug_assert_eq!(encoded.len(), body_len);
                    let hash_bytes = {
                        let _h_timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                        Crypto::hash256(&encoded)
                    };
                    let hash = UInt256::from(hash_bytes);
                    {
                        let _enc_timer = MptProfileTimer::new(profile, MptProfileStage::NodeEncode);
                        encoded.push(1u8);
                    }
                    node.set_cached_hash_mut(hash);
                    node.clear_dirty();
                    out.push((hash, encoded));
                    hash
                }
            }
        };
        Ok(hash)
    }

    pub(super) fn cache_flushed_node(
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

    pub(super) fn flush_dirty_node(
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
                    for slot in children.iter_mut() {
                        if let Some(child_arc) = slot.as_mut()
                            && child_arc.is_dirty()
                        {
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
}
