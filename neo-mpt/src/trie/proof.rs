use super::*;
impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    /// Returns the committed-root marker for this trie, or `None` while the
    /// in-memory root is still mutable.
    ///
    /// A dirty root means uncommitted updates are pending, so a proof built
    /// against it would describe state that may never be persisted. Callers
    /// that already hold a persisted root record can bypass this check with
    /// [`CommittedRoot::from_committed`].
    #[must_use]
    pub fn committed_root(&self) -> Option<CommittedRoot> {
        if self.root.is_dirty() {
            return None;
        }
        self.root_hash().map(CommittedRoot::from_committed)
    }

    /// Builds a Merkle proof for the supplied key.
    pub fn try_get_proof(&mut self, key: &[u8]) -> MptResult<Option<HashSet<Vec<u8>>>> {
        let mut path_buf = [0u8; MAX_KEY_LENGTH];
        let path = Self::encode_lookup_key_into(key, &mut path_buf)?;
        let mut nodes = Vec::new();
        if Self::get_proof_node(&mut self.cache, &mut self.root, path, &mut nodes)? {
            Ok(Some(nodes.into_iter().collect()))
        } else {
            Ok(None)
        }
    }

    /// Builds a Merkle proof for `key` under a committed root, reusing the
    /// cached bundle when one exists.
    ///
    /// `committed` must name the finalized root this trie is pinned to and
    /// `namespace` must identify the node store backing it. Both are part of
    /// the cache key, so proofs for distinct roots, distinct stores or distinct
    /// keys can never be confused.
    ///
    /// # Errors
    ///
    /// Rejects a mutable (`dirty`) root, an empty trie and a marker that does
    /// not match the trie's own root hash, so a speculative root can never be
    /// cached. A key that is absent from the trie yields `Ok(None)` and is not
    /// cached.
    pub fn get_proof_cached(
        &mut self,
        cache: &ProofCache,
        committed: CommittedRoot,
        namespace: ProofCacheNamespace,
        key: &[u8],
    ) -> MptResult<Option<Arc<ProofBundle>>> {
        if self.root.is_dirty() {
            return Err(speculative_root_error(
                "trie root has uncommitted updates and is not immutable",
            ));
        }
        let root_hash = self
            .root_hash()
            .ok_or_else(|| speculative_root_error("trie is empty and has no root"))?;
        if root_hash != committed.hash() {
            return Err(speculative_root_error(format_args!(
                "committed root {} does not match trie root {root_hash}",
                committed.hash()
            )));
        }
        // Validate the key before inserting anything, so malformed requests can
        // never occupy a cache slot.
        let mut path_buf = [0u8; MAX_KEY_LENGTH];
        let path = Self::encode_lookup_key_into(key, &mut path_buf)?;
        let cache_key = ProofCacheKey::new(committed, namespace, key);
        cache.get_or_construct(&cache_key, || {
            let mut nodes = Vec::new();
            if Self::get_proof_node(&mut self.cache, &mut self.root, path, &mut nodes)? {
                Ok(Some(nodes))
            } else {
                Ok(None)
            }
        })
    }

    /// Verifies a Merkle proof captured from `try_get_proof` against the provided root hash.
    ///
    /// Verification needs no store, so callers that do not have a trie at hand
    /// use the free [`super::super::verify_proof`] instead.
    pub fn verify_proof(root: UInt256, key: &[u8], proof: &HashSet<Vec<u8>>) -> MptResult<Vec<u8>> {
        super::super::verify_proof(root, key, proof)
    }
}

/// Verifies a Merkle proof captured from [`Trie::try_get_proof`] against the
/// provided root hash and returns the proven value.
///
/// The proof nodes are the only input: they are indexed by their content hash
/// and walked directly over raw node slices without building an intermediate
/// `MemorySnapshot` or `Trie`.
///
/// # Errors
///
/// Returns an error when the nodes do not hash-link to `root`, a node is
/// malformed, or `key` is absent from the proven path.
pub fn verify_proof(root: UInt256, key: &[u8], proof: &HashSet<Vec<u8>>) -> MptResult<Vec<u8>> {
    verify_proof_slices(root, key, proof.iter().map(Vec::as_slice))
}

/// Zero-copy slice-based MPT Merkle proof verifier shared by [`verify_proof`]
/// and [`crate::StateProof::verify`].
pub(crate) fn verify_proof_slices<'a>(
    root: UInt256,
    key: &[u8],
    proof: impl IntoIterator<Item = &'a [u8]>,
) -> MptResult<Vec<u8>> {
    use neo_primitives::codec::MemoryReader;
    use smallvec::SmallVec;

    if key.is_empty() {
        return Err(MptError::key(
            "the key cannot be empty; at least one nibble is required",
        ));
    }
    let nibble_len = key.len().saturating_mul(2);
    if nibble_len > crate::node::MAX_KEY_LENGTH {
        return Err(MptError::key(format!(
            "key length {nibble_len} exceeds maximum {}",
            crate::node::MAX_KEY_LENGTH
        )));
    }
    let mut path_buf = [0u8; crate::node::MAX_KEY_LENGTH];
    for (i, &byte) in key.iter().enumerate() {
        path_buf[i * 2] = byte >> 4;
        path_buf[i * 2 + 1] = byte & 0x0f;
    }
    let mut path: &[u8] = &path_buf[..nibble_len];

    // Index raw proof node slices by their Hash256 without copying node bytes
    // or allocating an Arc<MemorySnapshot> / Trie.
    let mut indexed: SmallVec<[(UInt256, &'a [u8]); 24]> = SmallVec::new();
    for raw in proof {
        let hash = UInt256::from(Crypto::hash256(raw));
        indexed.push((hash, raw));
    }
    let lookup_map: Option<std::collections::HashMap<UInt256, &'a [u8]>> = if indexed.len() > 24 {
        Some(indexed.iter().copied().collect())
    } else {
        None
    };

    const MAX_TRAVERSAL_STEPS: usize = crate::node::MAX_KEY_LENGTH * 2 + 4;
    let mut current_hash = root;
    let mut steps = 0usize;

    loop {
        steps += 1;
        if steps > MAX_TRAVERSAL_STEPS {
            return Err(MptError::invalid("MPT proof traversal step limit exceeded"));
        }

        let raw = if let Some(ref map) = lookup_map {
            map.get(&current_hash).copied()
        } else {
            indexed
                .iter()
                .find_map(|&(h, bytes)| (h == current_hash).then_some(bytes))
        }
        .ok_or_else(|| MptError::storage("unable to resolve hash during proof verification"))?;

        let mut reader = MemoryReader::new(raw);
        let node_type = NodeType::from_byte(reader.read_byte()?)
            .map_err(|e| MptError::invalid(format!("invalid proof node type: {e}")))?;

        #[inline]
        fn take_slice<'b>(
            buf: &'b [u8],
            reader: &mut MemoryReader<'_>,
            len: usize,
        ) -> MptResult<&'b [u8]> {
            let start = reader.position();
            let end = start
                .checked_add(len)
                .filter(|&e| e <= buf.len())
                .ok_or_else(|| MptError::invalid("truncated MPT proof node"))?;
            reader.set_position(end)?;
            Ok(&buf[start..end])
        }

        match node_type {
            NodeType::LeafNode => {
                let len = reader.read_var_int(crate::node::MAX_VALUE_LENGTH as u64)? as usize;
                let value = take_slice(raw, &mut reader, len)?;
                if reader.position() != raw.len() {
                    return Err(MptError::invalid("proof leaf node carries trailing bytes"));
                }
                if path.is_empty() {
                    return Ok(value.to_vec());
                }
                return Err(MptError::key("key not found in MPT proof"));
            }
            NodeType::Empty => {
                if reader.position() != raw.len() {
                    return Err(MptError::invalid("proof empty node carries trailing bytes"));
                }
                return Err(MptError::key("key not found in MPT proof"));
            }
            NodeType::HashNode => {
                return Err(MptError::invalid(
                    "hash node resolved to another hash node during proof",
                ));
            }
            NodeType::ExtensionNode => {
                let ext_len = reader.read_var_int(crate::node::MAX_KEY_LENGTH as u64)? as usize;
                if ext_len == 0 {
                    return Err(MptError::invalid("extension node key cannot be empty"));
                }
                let ext_key = take_slice(raw, &mut reader, ext_len)?;
                let child_type = NodeType::from_byte(reader.read_byte()?)
                    .map_err(|e| MptError::invalid(format!("invalid extension child type: {e}")))?;
                let next_hash = match child_type {
                    NodeType::Empty => None,
                    NodeType::HashNode => Some(UInt256::from(reader.read_array::<32>()?)),
                    _ => {
                        return Err(MptError::invalid(
                            "serialized MPT child must be Empty or HashNode",
                        ));
                    }
                };
                if reader.position() != raw.len() {
                    return Err(MptError::invalid(
                        "proof extension node carries trailing bytes",
                    ));
                }
                if !path.starts_with(ext_key) {
                    return Err(MptError::key("key not found in MPT proof"));
                }
                path = &path[ext_key.len()..];
                let Some(next) = next_hash else {
                    return Err(MptError::key("key not found in MPT proof"));
                };
                current_hash = next;
            }
            NodeType::BranchNode => {
                let target_idx = if path.is_empty() {
                    BRANCH_VALUE_INDEX
                } else {
                    let idx = path[0] as usize;
                    path = &path[1..];
                    idx
                };
                let mut target_hash = None;
                for idx in 0..crate::node::BRANCH_CHILD_COUNT {
                    let child_type = NodeType::from_byte(reader.read_byte()?).map_err(|e| {
                        MptError::invalid(format!("invalid branch child type: {e}"))
                    })?;
                    match child_type {
                        NodeType::Empty => {}
                        NodeType::HashNode => {
                            let h = UInt256::from(reader.read_array::<32>()?);
                            if idx == target_idx {
                                target_hash = Some(h);
                            }
                        }
                        _ => {
                            return Err(MptError::invalid(
                                "serialized MPT child must be Empty or HashNode",
                            ));
                        }
                    }
                }
                if reader.position() != raw.len() {
                    return Err(MptError::invalid(
                        "proof branch node carries trailing bytes",
                    ));
                }
                let Some(next) = target_hash else {
                    return Err(MptError::key("key not found in MPT proof"));
                };
                current_hash = next;
            }
        }
    }
}

impl<S> Trie<S>
where
    S: MptStoreSnapshot,
{
    fn get_proof_node(
        cache: &mut MptCache<S>,
        mut node: &mut Node,
        mut path: &[u8],
        proof: &mut Vec<Vec<u8>>,
    ) -> MptResult<bool> {
        const MAX_TRAVERSAL_STEPS: usize = MAX_KEY_LENGTH * 2 + 4;
        let mut steps = 0usize;

        loop {
            steps += 1;
            if steps > MAX_TRAVERSAL_STEPS {
                return Err(MptError::invalid("MPT proof traversal step limit exceeded"));
            }

            match node.node_type {
                NodeType::LeafNode => {
                    if path.is_empty() {
                        proof.push(node.to_array_without_reference()?);
                        return Ok(true);
                    }
                    return Ok(false);
                }
                NodeType::Empty => return Ok(false),
                NodeType::HashNode => {
                    let resolved = cache
                        .resolve_node(&node.hash())?
                        .ok_or_else(|| MptError::storage("unable to resolve hash during proof"))?;
                    if resolved.node_type == NodeType::HashNode {
                        return Err(MptError::invalid(
                            "hash node resolved to another hash node during proof",
                        ));
                    }
                    *node = resolved;
                }
                NodeType::BranchNode => {
                    proof.push(node.to_array_without_reference()?);
                    let index = if path.is_empty() {
                        BRANCH_VALUE_INDEX
                    } else {
                        let idx = path[0] as usize;
                        path = &path[1..];
                        idx
                    };
                    if node.child(index).is_none() {
                        return Ok(false);
                    }
                    node = node
                        .get_child_mut(index)
                        .ok_or_else(|| MptError::invalid("branch child index out of bounds"))?;
                }
                NodeType::ExtensionNode => {
                    if path.starts_with(node.key()) {
                        proof.push(node.to_array_without_reference()?);
                        let consumed = node.key().len();
                        path = &path[consumed..];
                        node = node
                            .get_next_mut()
                            .ok_or_else(|| MptError::invalid("extension node missing child"))?;
                    } else {
                        return Ok(false);
                    }
                }
            }
        }
    }
}
