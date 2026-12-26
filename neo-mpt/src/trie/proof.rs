#![allow(unsafe_code)]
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

    /// Builds a deduplicated StateService wire-encoded Merkle proof for `key`
    /// directly without building an intermediate `HashSet<Vec<u8>>`.
    pub fn try_get_proof_encoded(&mut self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        let mut path_buf = [0u8; MAX_KEY_LENGTH];
        let path = Self::encode_lookup_key_into(key, &mut path_buf)?;
        let mut nodes = Vec::with_capacity(16);
        if !Self::get_proof_node(&mut self.cache, &mut self.root, path, &mut nodes)? {
            return Ok(None);
        }
        let mut unique: smallvec::SmallVec<[&[u8]; 24]> =
            smallvec::SmallVec::with_capacity(nodes.len());
        for node in &nodes {
            let slice = node.as_slice();
            if !unique.contains(&slice) {
                unique.push(slice);
            }
        }
        Ok(Some(crate::StateProof::encode_slices(key, &unique)?))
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
    verify_proof_slices_with(root, key, proof, <[u8]>::to_vec)
}

/// Zero-copy slice-based MPT Merkle proof verifier invoking `on_value` with the
/// proven leaf slice directly without allocating an intermediate `Vec<u8>`.
pub(crate) fn verify_proof_slices_with<'a, R>(
    root: UInt256,
    key: &[u8],
    proof: impl IntoIterator<Item = &'a [u8]>,
    on_value: impl FnOnce(&'a [u8]) -> R,
) -> MptResult<R> {
    use core::mem::MaybeUninit;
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
    let mut path_buf = MaybeUninit::<[u8; crate::node::MAX_KEY_LENGTH]>::uninit();
    // SAFETY: `nibble_len == key.len() * 2 <= MAX_KEY_LENGTH`, so writing `2 * key.len()`
    // nibbles into `path_buf` is strictly in-bounds and fully initializes `..nibble_len`.
    let mut path: &[u8] = unsafe {
        let dst = path_buf.as_mut_ptr().cast::<u8>();
        for (i, &byte) in key.iter().enumerate() {
            dst.add(i * 2).write(byte >> 4);
            dst.add(i * 2 + 1).write(byte & 0x0f);
        }
        core::slice::from_raw_parts(dst, nibble_len)
    };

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

    struct ProofCursor<'b> {
        cur: *const u8,
        end: *const u8,
        _marker: core::marker::PhantomData<&'b [u8]>,
    }
    impl<'b> ProofCursor<'b> {
        #[inline(always)]
        fn new(raw: &'b [u8]) -> Self {
            let cur = raw.as_ptr();
            // SAFETY: `raw.len()` stays within the slice's allocation.
            let end = unsafe { cur.add(raw.len()) };
            Self {
                cur,
                end,
                _marker: core::marker::PhantomData,
            }
        }
        #[inline(always)]
        fn remaining(&self) -> usize {
            // SAFETY: `self.cur <= self.end` within the same slice allocation.
            unsafe { self.end.offset_from(self.cur) as usize }
        }
        #[inline(always)]
        fn is_eof(&self) -> bool {
            self.cur == self.end
        }
        #[inline(always)]
        fn read_byte(&mut self) -> MptResult<u8> {
            if self.cur >= self.end {
                return Err(MptError::invalid("truncated MPT proof node"));
            }
            // SAFETY: `self.cur < self.end` was just verified.
            unsafe {
                let b = *self.cur;
                self.cur = self.cur.add(1);
                Ok(b)
            }
        }
        #[inline(always)]
        fn read_var_int(&mut self, max: u64) -> MptResult<usize> {
            let first = self.read_byte()?;
            let val = if first < 0xFD {
                u64::from(first)
            } else if first == 0xFD {
                if self.remaining() < 2 {
                    return Err(MptError::invalid("truncated MPT proof node"));
                }
                // SAFETY: `self.remaining() >= 2`.
                let v = unsafe {
                    let raw = core::ptr::read_unaligned(self.cur.cast::<u16>());
                    self.cur = self.cur.add(2);
                    u16::from_le(raw)
                };
                u64::from(v)
            } else if first == 0xFE {
                if self.remaining() < 4 {
                    return Err(MptError::invalid("truncated MPT proof node"));
                }
                // SAFETY: `self.remaining() >= 4`.
                let v = unsafe {
                    let raw = core::ptr::read_unaligned(self.cur.cast::<u32>());
                    self.cur = self.cur.add(4);
                    u32::from_le(raw)
                };
                u64::from(v)
            } else {
                if self.remaining() < 8 {
                    return Err(MptError::invalid("truncated MPT proof node"));
                }
                // SAFETY: `self.remaining() >= 8`.
                unsafe {
                    let raw = core::ptr::read_unaligned(self.cur.cast::<u64>());
                    self.cur = self.cur.add(8);
                    u64::from_le(raw)
                }
            };
            if val > max {
                return Err(MptError::invalid("MPT proof length exceeds limit"));
            }
            Ok(val as usize)
        }
        #[inline(always)]
        fn take_slice(&mut self, len: usize) -> MptResult<&'b [u8]> {
            if self.remaining() < len {
                return Err(MptError::invalid("truncated MPT proof node"));
            }
            // SAFETY: `self.remaining() >= len` guarantees `cur..cur + len` is valid.
            unsafe {
                let s = core::slice::from_raw_parts(self.cur, len);
                self.cur = self.cur.add(len);
                Ok(s)
            }
        }
        #[inline(always)]
        fn read_hash(&mut self) -> MptResult<UInt256> {
            if self.remaining() < 32 {
                return Err(MptError::invalid("truncated MPT proof node"));
            }
            // SAFETY: `self.remaining() >= 32`.
            let bytes = unsafe {
                let b = core::ptr::read_unaligned(self.cur.cast::<[u8; 32]>());
                self.cur = self.cur.add(32);
                b
            };
            Ok(UInt256::from(bytes))
        }
    }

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

        let mut cursor = ProofCursor::new(raw);
        let node_type = NodeType::from_byte(cursor.read_byte()?)
            .map_err(|e| MptError::invalid(format!("invalid proof node type: {e}")))?;

        match node_type {
            NodeType::LeafNode => {
                let len = cursor.read_var_int(crate::node::MAX_VALUE_LENGTH as u64)?;
                let value = cursor.take_slice(len)?;
                if !cursor.is_eof() {
                    return Err(MptError::invalid("proof leaf node carries trailing bytes"));
                }
                if path.is_empty() {
                    return Ok(on_value(value));
                }
                return Err(MptError::key("key not found in MPT proof"));
            }
            NodeType::Empty => {
                if !cursor.is_eof() {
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
                let ext_len = cursor.read_var_int(crate::node::MAX_KEY_LENGTH as u64)?;
                if ext_len == 0 {
                    return Err(MptError::invalid("extension node key cannot be empty"));
                }
                let ext_key = cursor.take_slice(ext_len)?;
                let child_type = NodeType::from_byte(cursor.read_byte()?)
                    .map_err(|e| MptError::invalid(format!("invalid extension child type: {e}")))?;
                let next_hash = match child_type {
                    NodeType::Empty => None,
                    NodeType::HashNode => Some(cursor.read_hash()?),
                    _ => {
                        return Err(MptError::invalid(
                            "serialized MPT child must be Empty or HashNode",
                        ));
                    }
                };
                if !cursor.is_eof() {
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
                    let child_type = NodeType::from_byte(cursor.read_byte()?).map_err(|e| {
                        MptError::invalid(format!("invalid branch child type: {e}"))
                    })?;
                    match child_type {
                        NodeType::Empty => {}
                        NodeType::HashNode => {
                            let h = cursor.read_hash()?;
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
                if !cursor.is_eof() {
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
