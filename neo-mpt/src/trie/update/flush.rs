//! Dirty-subtree hashing, stack-buffer encoding, and fast full-state flushing helpers.

use super::*;
use neo_cryptography::Crypto;
use neo_primitives::codec::serializable::helper::get_var_size_bytes;
use neo_primitives::codec::var_int::write_var_int;
#[cfg(feature = "parallel")]
use rayon::prelude::*;

impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    pub(crate) fn serial_hash_subtrees(node: &Node, profile: Option<&MptProfile>) -> MptResult<()> {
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

    pub(crate) fn parallel_hash_subtrees(
        node: &Node,
        profile: Option<&MptProfile>,
    ) -> MptResult<()> {
        let _timer = MptProfileTimer::new(profile, MptProfileStage::Hash);
        #[cfg(feature = "parallel")]
        let should_parallel = Self::count_dirty_nodes_up_to(node, PARALLEL_HASH_MIN_DIRTY_NODES)
            >= PARALLEL_HASH_MIN_DIRTY_NODES;
        #[cfg(not(feature = "parallel"))]
        let should_parallel = false;
        if !should_parallel {
            return Self::serial_hash_subtrees_depth(node, profile);
        }
        #[cfg(feature = "parallel")]
        let budget = rayon::current_num_threads().saturating_mul(4).max(8);
        #[cfg(not(feature = "parallel"))]
        let budget = 0;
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
                    #[cfg(feature = "parallel")]
                    children
                        .par_iter()
                        .flatten()
                        .filter(|c| c.is_dirty())
                        .try_for_each(|child| {
                            Self::parallel_hash_subtrees_budget(child, child_budget, profile)
                        })?;
                    #[cfg(not(feature = "parallel"))]
                    {
                        let _ = child_budget;
                        for child in children.iter().flatten() {
                            if child.is_dirty() {
                                Self::serial_hash_subtrees_depth(child, profile)?;
                            }
                        }
                    }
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

    /// Fused single-pass bottom-up dirty-node hash and flat-arena store encoding
    /// into a caller-provided reusable [`MptEncodedNodes`] buffer (zero per-node
    /// heap allocations).
    pub(super) fn flush_fast_full_state_into(
        root: &mut Node,
        parallel_hash: bool,
        profile: Option<&MptProfile>,
        out: &mut MptEncodedNodes,
    ) -> MptResult<()> {
        out.clear();
        if !root.is_dirty() {
            return Ok(());
        }
        let _hash_timer = MptProfileTimer::new(profile, MptProfileStage::Hash);
        #[cfg(feature = "parallel")]
        let split_budget = if parallel_hash
            && Self::count_dirty_nodes_up_to(root, PARALLEL_HASH_MIN_DIRTY_NODES)
                >= PARALLEL_HASH_MIN_DIRTY_NODES
        {
            rayon::current_num_threads().saturating_mul(4).max(8)
        } else {
            0
        };
        #[cfg(not(feature = "parallel"))]
        let split_budget = {
            let _ = parallel_hash;
            0
        };
        let _ = Self::flush_fast_node(root, split_budget, profile, out)?;
        Ok(())
    }

    fn flush_fast_node(
        node: &mut Node,
        split_budget: usize,
        profile: Option<&MptProfile>,
        out: &mut MptEncodedNodes,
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
                let start = out.bytes.len();
                out.bytes.reserve(1 + get_var_size_bytes(value) + 1);
                {
                    let _ser_timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    out.bytes.push(NodeType::LeafNode.to_byte());
                    write_var_int(value.len() as u64, &mut out.bytes);
                    out.bytes.extend_from_slice(value);
                }
                let hash_bytes = {
                    let _h_timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    Crypto::hash256(&out.bytes[start..])
                };
                let hash = UInt256::from(hash_bytes);
                {
                    let _enc_timer = MptProfileTimer::new(profile, MptProfileStage::NodeEncode);
                    out.bytes.push(1u8);
                }
                let end = out.bytes.len();
                node.set_cached_hash_mut(hash);
                node.clear_dirty();
                out.entries.push((hash, start, end));
                return Ok(hash);
            }
            NodeType::ExtensionNode => {
                // Check `is_dirty()` immutably BEFORE `get_next_mut()` so clean shared
                // children never trigger an unnecessary `Arc::make_mut` clone.
                let child_hash = if node.next().is_some_and(|next| next.is_dirty()) {
                    let next = node.get_next_mut().ok_or_else(|| {
                        MptError::invalid("extension node without child during serialization")
                    })?;
                    Self::flush_fast_node(next, split_budget, profile, out)?
                } else if let Some(next) = node.next() {
                    match next.node_type {
                        NodeType::HashNode => next.hash(),
                        _ => next.try_hash_profiled(profile)?,
                    }
                } else {
                    return Err(MptError::invalid(
                        "extension node without child during serialization",
                    ));
                };
                let key = node.key();
                let start = out.bytes.len();
                out.bytes.reserve(1 + get_var_size_bytes(key) + 1 + 32 + 1);
                {
                    let _ser_timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    out.bytes.push(NodeType::ExtensionNode.to_byte());
                    write_var_int(key.len() as u64, &mut out.bytes);
                    out.bytes.extend_from_slice(key);
                    out.bytes.push(NodeType::HashNode.to_byte());
                    out.bytes.extend_from_slice(child_hash.as_ref());
                }
                let hash_bytes = {
                    let _h_timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    Crypto::hash256(&out.bytes[start..])
                };
                let hash = UInt256::from(hash_bytes);
                {
                    let _enc_timer = MptProfileTimer::new(profile, MptProfileStage::NodeEncode);
                    out.bytes.push(1u8);
                }
                let end = out.bytes.len();
                node.set_cached_hash_mut(hash);
                node.clear_dirty();
                out.entries.push((hash, start, end));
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

                let mut child_hashes: [Option<UInt256>; BRANCH_CHILD_COUNT] =
                    [None; BRANCH_CHILD_COUNT];
                let mut non_empty = 0usize;
                if split_budget > 1 && dirty_count >= 2 && (non_leaf_dirty >= 2 || dirty_count >= 4)
                {
                    // Stop splitting once a branch fans out across >= 4 dirty nibbles so each
                    // worker streams its subtree into a single flat `MptEncodedNodes` buffer
                    // instead of repeatedly re-copying bytes up multiple parallel tree levels.
                    let child_budget = if split_budget >= dirty_count.saturating_mul(2) {
                        split_budget / dirty_count
                    } else if dirty_count < 4 {
                        (split_budget / dirty_count).max(1)
                    } else {
                        0
                    };
                    #[cfg(feature = "parallel")]
                    let worker_results: Vec<
                        MptResult<(Option<UInt256>, MptEncodedNodes)>,
                    > = children
                        .par_iter_mut()
                        .map(|slot| {
                            let Some(child_arc) = slot.as_mut() else {
                                return Ok((None, MptEncodedNodes::new()));
                            };
                            if child_arc.is_dirty() {
                                let child = Arc::make_mut(child_arc);
                                let mut local_out = MptEncodedNodes::with_capacity(64);
                                let h = Self::flush_fast_node(
                                    child,
                                    child_budget,
                                    profile,
                                    &mut local_out,
                                )?;
                                Ok((Some(h), local_out))
                            } else if child_arc.is_empty() {
                                Ok((None, MptEncodedNodes::new()))
                            } else {
                                let h = match child_arc.node_type {
                                    NodeType::HashNode => child_arc.hash(),
                                    _ => child_arc.try_hash_profiled(profile)?,
                                };
                                Ok((Some(h), MptEncodedNodes::new()))
                            }
                        })
                        .collect();
                    #[cfg(not(feature = "parallel"))]
                    let worker_results: Vec<
                        MptResult<(Option<UInt256>, MptEncodedNodes)>,
                    > = {
                        let _ = child_budget;
                        Vec::new()
                    };
                    let mut total_bytes = 0usize;
                    let mut total_entries = 0usize;
                    for (_, local_out) in worker_results.iter().flatten() {
                        total_bytes += local_out.total_value_bytes();
                        total_entries += local_out.len();
                    }
                    out.reserve(total_entries, total_bytes);
                    for (idx, res) in worker_results.into_iter().enumerate() {
                        let (h, local_out) = res?;
                        if h.is_some() {
                            non_empty += 1;
                        }
                        child_hashes[idx] = h;
                        if !local_out.is_empty() {
                            out.append(&local_out);
                        }
                    }
                } else {
                    // Serial path: recurse dirty children once into stack `child_hashes`,
                    // then encode the branch directly into `out.bytes` with zero heap allocs.
                    for (idx, slot) in children.iter_mut().enumerate() {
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
                        if slot_hash.is_some() {
                            non_empty += 1;
                        }
                        child_hashes[idx] = slot_hash;
                    }
                }

                let body_len = 1 + non_empty * 33 + (BRANCH_CHILD_COUNT - non_empty);
                let start = out.bytes.len();
                out.bytes.reserve(body_len + 1);
                {
                    let _ser_timer = MptProfileTimer::new(profile, MptProfileStage::Serialization);
                    out.bytes.push(NodeType::BranchNode.to_byte());
                    for slot_hash in &child_hashes {
                        if let Some(h) = slot_hash {
                            out.bytes.push(NodeType::HashNode.to_byte());
                            out.bytes.extend_from_slice(h.as_ref());
                        } else {
                            out.bytes.push(NodeType::Empty.to_byte());
                        }
                    }
                }
                debug_assert_eq!(out.bytes.len() - start, body_len);
                let hash_bytes = {
                    let _h_timer = MptProfileTimer::new(profile, MptProfileStage::Hash256);
                    Crypto::hash256(&out.bytes[start..])
                };
                let hash = UInt256::from(hash_bytes);
                {
                    let _enc_timer = MptProfileTimer::new(profile, MptProfileStage::NodeEncode);
                    out.bytes.push(1u8);
                }
                let end = out.bytes.len();
                node.set_cached_hash_mut(hash);
                node.clear_dirty();
                out.entries.push((hash, start, end));
                hash
            }
        };
        Ok(hash)
    }

    pub(super) fn cache_flushed_node(
        cache: &mut MptCache<S>,
        node: &mut Node,
        profile: Option<&MptProfile>,
        known_absent_in_store: bool,
    ) -> MptResult<bool> {
        let (hash, preimage) = node.try_hash_and_encode_mut(profile)?;
        if cache.use_fast_full_state_commit() {
            node.clear_dirty();
            if !cache.has_entry(&hash) {
                return cache.stage_fast_full_state_node_encoded(hash, node.node_type, preimage);
            }
        }
        cache.put_flushed_node_preimage(hash, node, preimage, known_absent_in_store)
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
            NodeType::LeafNode => Self::cache_flushed_node(cache, node, profile, false),
            NodeType::ExtensionNode => {
                let mut child_absent = false;
                if node.next().is_some_and(|next| next.is_dirty())
                    && let Some(next) = node.get_next_mut()
                {
                    child_absent = Self::flush_dirty_node(cache, next, profile)?;
                }
                Self::cache_flushed_node(cache, node, profile, child_absent)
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
                Self::cache_flushed_node(cache, node, profile, any_child_absent)
            }
        }
    }
}
