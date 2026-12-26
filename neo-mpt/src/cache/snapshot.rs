use super::super::error::MptResult;
use super::global_cache::key_with_prefix;
use neo_primitives::UInt256;
use parking_lot::Mutex;
use std::collections::HashMap;

/// Flat contiguous byte arena of encoded full-state MPT nodes ready for flush.
///
/// Reused across block commits via [`super::MptScratch`], eliminating per-node
/// `Vec<u8>` allocations during `flush_fast_node` and enabling zero-copy staging
/// into store write arenas.
#[derive(Clone, Debug, Default)]
pub struct MptEncodedNodes {
    pub(crate) bytes: Vec<u8>,
    pub(crate) entries: Vec<(UInt256, usize, usize)>,
}

impl MptEncodedNodes {
    /// Creates an empty encoded-node buffer.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bytes: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// Creates an empty buffer pre-reserved for `node_cap` nodes.
    #[inline]
    #[must_use]
    pub fn with_capacity(node_cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(node_cap.saturating_mul(96)),
            entries: Vec::with_capacity(node_cap),
        }
    }

    /// Number of encoded nodes currently buffered.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no nodes are buffered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total serialized value bytes across all buffered nodes.
    #[inline]
    #[must_use]
    pub fn total_value_bytes(&self) -> usize {
        self.bytes.len()
    }

    /// Clears buffered nodes while keeping backing allocations warm.
    #[inline]
    pub fn clear(&mut self) {
        self.bytes.clear();
        self.entries.clear();
    }

    /// Reserves capacity for `additional_entries` nodes and `additional_bytes` bytes.
    #[inline]
    pub fn reserve(&mut self, additional_entries: usize, additional_bytes: usize) {
        self.entries.reserve(additional_entries);
        self.bytes.reserve(additional_bytes);
    }

    /// Appends one pre-encoded `(hash, value)` node.
    #[inline]
    pub fn push_slice(&mut self, hash: UInt256, value: &[u8]) {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(value);
        let end = self.bytes.len();
        self.entries.push((hash, start, end));
    }

    /// Appends every encoded node from `other` with one contiguous byte copy.
    pub fn append(&mut self, other: &Self) {
        if other.entries.is_empty() {
            return;
        }
        let base = self.bytes.len();
        self.bytes.extend_from_slice(&other.bytes);
        self.entries.reserve(other.entries.len());
        for &(hash, start, end) in &other.entries {
            self.entries.push((hash, base + start, base + end));
        }
    }

    /// Retains only entries matching `predicate`.
    pub fn retain(&mut self, mut predicate: impl FnMut(&UInt256) -> bool) {
        self.entries.retain(|(hash, _, _)| predicate(hash));
    }

    /// Iterates borrowed `(hash, encoded_bytes)` pairs.
    #[inline]
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&UInt256, &[u8])> + '_ {
        self.entries
            .iter()
            .map(|(hash, start, end)| (hash, &self.bytes[*start..*end]))
    }
}

/// Flat contiguous byte arena of encoded path-addressed MPT nodes (`[0xf1, path...] -> value`)
/// ready for a single batched upsert without per-node `Vec<u8>` allocations.
#[derive(Clone, Debug, Default)]
pub struct MptEncodedPathNodes {
    bytes: Vec<u8>,
    /// `(key_start, key_len, val_start, val_end)` spans into `bytes`.
    entries: Vec<(u32, u32, u32, u32)>,
}

impl MptEncodedPathNodes {
    /// Creates an empty encoded path-node buffer.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bytes: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// Creates an empty encoded path-node buffer pre-reserved for `node_cap` nodes.
    #[inline]
    #[must_use]
    pub fn with_capacity(node_cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(node_cap.saturating_mul(112)),
            entries: Vec::with_capacity(node_cap),
        }
    }

    /// Number of encoded path nodes currently buffered.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no path nodes are buffered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total byte length of all buffered keys and values combined.
    #[inline]
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.bytes.len()
    }

    /// Reserves room for `additional_entries` nodes and `additional_bytes` arena bytes.
    #[inline]
    pub fn reserve(&mut self, additional_entries: usize, additional_bytes: usize) {
        self.entries.reserve(additional_entries);
        self.bytes.reserve(additional_bytes);
    }

    /// Appends every encoded path node from `other` with one contiguous byte copy.
    pub fn append(&mut self, other: &Self) -> MptResult<()> {
        if other.entries.is_empty() {
            return Ok(());
        }
        let base_usize = self.bytes.len();
        let total_usize = base_usize.checked_add(other.bytes.len()).ok_or_else(|| {
            super::super::error::MptError::invalid("path node arena exceeds 4 GiB")
        })?;
        let base = u32::try_from(base_usize)
            .map_err(|_| super::super::error::MptError::invalid("path node arena exceeds 4 GiB"))?;
        let _ = u32::try_from(total_usize)
            .map_err(|_| super::super::error::MptError::invalid("path node arena exceeds 4 GiB"))?;
        self.bytes.extend_from_slice(&other.bytes);
        self.entries.reserve(other.entries.len());
        for &(k_start, k_len, v_start, v_end) in &other.entries {
            self.entries
                .push((base + k_start, k_len, base + v_start, base + v_end));
        }
        Ok(())
    }

    /// Clears buffered nodes while keeping backing allocations warm across commits.
    #[inline]
    pub fn clear(&mut self) {
        self.bytes.clear();
        self.entries.clear();
    }

    /// Reserves room for a node value and returns its starting byte offset.
    #[inline]
    pub(crate) fn begin_value(&mut self, extra_cap: usize) -> usize {
        self.bytes.reserve(extra_cap);
        self.bytes.len()
    }

    /// Mutable access to the backing byte arena while encoding the current node body.
    #[inline]
    pub(crate) fn buf_mut(&mut self) -> &mut Vec<u8> {
        &mut self.bytes
    }

    /// Immutable slice view of the backing byte arena (e.g. for hashing the encoded body).
    #[inline]
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Records the completed value slice `val_start..current_len` together with
    /// the key `[key_prefix, path...]`.
    pub(crate) fn finish_node(
        &mut self,
        val_start: usize,
        key_prefix: u8,
        path: &[u8],
    ) -> MptResult<()> {
        let val_end = self.bytes.len();
        let key_start = val_end;
        let key_len = 1usize.saturating_add(path.len());
        self.bytes.reserve(key_len);
        self.bytes.push(key_prefix);
        self.bytes.extend_from_slice(path);
        let to_u32 = |v: usize| {
            u32::try_from(v).map_err(|_| {
                super::super::error::MptError::invalid("path node arena exceeds 4 GiB")
            })
        };
        self.entries.push((
            to_u32(key_start)?,
            to_u32(key_len)?,
            to_u32(val_start)?,
            to_u32(val_end)?,
        ));
        Ok(())
    }

    /// Iterates borrowed `(key_bytes, encoded_value_bytes)` pairs.
    #[inline]
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&[u8], &[u8])> + '_ {
        self.entries
            .iter()
            .map(|&(k_start, k_len, v_start, v_end)| {
                let ks = k_start as usize;
                let ke = ks + k_len as usize;
                (
                    &self.bytes[ks..ke],
                    &self.bytes[v_start as usize..v_end as usize],
                )
            })
    }
}

/// Abstraction over the persistence snapshot used by the trie cache.
pub trait MptStoreSnapshot: Send + Sync {
    /// Retrieves the serialized node associated with the specified key.
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>>;

    /// Zero-copy visitor over the serialized node bytes for `key`.
    /// Returns `Ok(true)` when found and `visitor` ran, `Ok(false)` when absent.
    fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> MptResult<bool> {
        match self.try_get(key)? {
            Some(bytes) => {
                visitor(&bytes);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Zero-copy visitor over the serialized node bytes for `(prefix, hash)`.
    fn with_node_bytes(
        &self,
        prefix: u8,
        hash: &UInt256,
        visitor: &mut dyn FnMut(&[u8]),
    ) -> MptResult<bool> {
        let key = key_with_prefix(prefix, hash);
        self.with_bytes(&key, visitor)
    }

    /// Persists the serialized node for the supplied key.
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()>;

    /// Persists a node, optionally using the cache's prior resolution to prove
    /// that the key was absent from the persistent store.
    ///
    /// Implementations that cannot use this information retain the original
    /// behavior. Implementations that use the hint must still reject conflicts
    /// already visible in their pending snapshot.
    fn put_with_hint(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
        _known_absent_in_store: bool,
    ) -> MptResult<()> {
        self.put(key, value)
    }

    /// Persists a content-addressed node for a full-state trie. Historical
    /// nodes are never reference-count pruned in this mode, so stores may
    /// upsert the node without first reading its unused reference count.
    /// The node body and its content hash remain unchanged.
    fn put_full_state(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.put_with_hint(key, value, true)
    }

    /// Returns `false` for trusted local storage (e.g. MDBX) so `PathTrie::resolve_at`
    /// can trust `expected_hash` without re-serializing and double-SHA-256 hashing
    /// every cold node read. Keep `true` for untrusted proof/snap-sync sources.
    fn verify_path_node_hash_on_load(&self) -> bool {
        true
    }

    /// Removes the value associated with the supplied key.
    fn delete(&self, key: Vec<u8>) -> MptResult<()>;

    /// Retrieves the serialized node identified by `(prefix, hash)` without
    /// requiring callers to build an intermediate key buffer when the snapshot
    /// namespaces keys itself.
    fn try_get_node(&self, prefix: u8, hash: &UInt256) -> MptResult<Option<Vec<u8>>> {
        let key = key_with_prefix(prefix, hash);
        self.try_get(&key)
    }

    /// Retrieves a batch of serialized nodes identified by `(prefix, hash)` in
    /// caller order.
    fn try_multi_get_nodes(
        &self,
        prefix: u8,
        hashes: &[UInt256],
    ) -> MptResult<Vec<Option<Vec<u8>>>> {
        hashes
            .iter()
            .map(|hash| self.try_get_node(prefix, hash))
            .collect()
    }

    /// Persists the node identified by `(prefix, hash)` with an absence hint.
    fn put_with_hint_node(
        &self,
        prefix: u8,
        hash: &UInt256,
        value: Vec<u8>,
        known_absent_in_store: bool,
    ) -> MptResult<()> {
        self.put_with_hint(key_with_prefix(prefix, hash), value, known_absent_in_store)
    }

    /// Persists a content-addressed full-state node identified by `(prefix, hash)`.
    fn put_full_state_node(&self, prefix: u8, hash: &UInt256, value: Vec<u8>) -> MptResult<()> {
        self.put_full_state(key_with_prefix(prefix, hash), value)
    }

    /// Persists a batch of content-addressed full-state nodes under `prefix`.
    fn put_full_state_nodes(&self, prefix: u8, nodes: Vec<(UInt256, Vec<u8>)>) -> MptResult<()> {
        for (hash, value) in nodes {
            self.put_full_state_node(prefix, &hash, value)?;
        }
        Ok(())
    }

    /// Persists a batch of content-addressed full-state nodes under `prefix`,
    /// consuming the batch while leaving its outer vector allocation available
    /// for reuse by the caller.
    fn put_full_state_nodes_draining(
        &self,
        prefix: u8,
        nodes: &mut Vec<(UInt256, Vec<u8>)>,
    ) -> MptResult<()> {
        self.put_full_state_nodes(prefix, std::mem::take(nodes))
    }

    /// Persists a flat encoded batch of content-addressed full-state nodes under
    /// `prefix` without requiring per-node `Vec<u8>` ownership.
    fn put_full_state_nodes_encoded(&self, prefix: u8, nodes: &MptEncodedNodes) -> MptResult<()> {
        let mut owned = Vec::with_capacity(nodes.len());
        for (hash, value) in nodes.iter() {
            owned.push((*hash, value.to_vec()));
        }
        self.put_full_state_nodes(prefix, owned)
    }

    /// Persists a batch of path-addressed MPT nodes (`[0xf1, path...] -> encoded`).
    fn put_path_nodes_encoded(&self, nodes: &MptEncodedPathNodes) -> MptResult<()> {
        for (key, value) in nodes.iter() {
            self.put(key.to_vec(), value.to_vec())?;
        }
        Ok(())
    }

    /// Removes the node identified by `(prefix, hash)`.
    fn delete_node(&self, prefix: u8, hash: &UInt256) -> MptResult<()> {
        self.delete(key_with_prefix(prefix, hash))
    }
}

/// A mutex-guarded in-memory node store implementing [`MptStoreSnapshot`].
///
/// Used wherever an isolated ephemeral node store is needed: proof
/// verification in this crate and in the state service, plus tests.
#[derive(Debug, Default)]
pub struct MemorySnapshot {
    data: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
}

impl MemorySnapshot {
    /// Creates an empty snapshot store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl MptStoreSnapshot for MemorySnapshot {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        Ok(self.data.lock().get(key).cloned())
    }

    fn try_multi_get_nodes(
        &self,
        prefix: u8,
        hashes: &[UInt256],
    ) -> MptResult<Vec<Option<Vec<u8>>>> {
        let guard = self.data.lock();
        let mut key_buf = [0u8; 33];
        key_buf[0] = prefix;
        let mut out = Vec::with_capacity(hashes.len());
        for hash in hashes {
            key_buf[1..].copy_from_slice(hash.as_ref());
            out.push(guard.get(key_buf.as_slice()).cloned());
        }
        Ok(out)
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.data.lock().insert(key, value);
        Ok(())
    }

    fn put_full_state_nodes(&self, prefix: u8, nodes: Vec<(UInt256, Vec<u8>)>) -> MptResult<()> {
        let mut guard = self.data.lock();
        guard.reserve(nodes.len());
        for (hash, value) in nodes {
            guard.insert(key_with_prefix(prefix, &hash), value);
        }
        Ok(())
    }

    fn put_full_state_nodes_draining(
        &self,
        prefix: u8,
        nodes: &mut Vec<(UInt256, Vec<u8>)>,
    ) -> MptResult<()> {
        let mut guard = self.data.lock();
        guard.reserve(nodes.len());
        for (hash, value) in nodes.drain(..) {
            guard.insert(key_with_prefix(prefix, &hash), value);
        }
        Ok(())
    }

    fn put_full_state_nodes_encoded(&self, prefix: u8, nodes: &MptEncodedNodes) -> MptResult<()> {
        let mut guard = self.data.lock();
        guard.reserve(nodes.len());
        for (hash, value) in nodes.iter() {
            guard.insert(key_with_prefix(prefix, hash), value.to_vec());
        }
        Ok(())
    }

    fn put_path_nodes_encoded(&self, nodes: &MptEncodedPathNodes) -> MptResult<()> {
        let mut guard = self.data.lock();
        guard.reserve(nodes.len());
        for (key, value) in nodes.iter() {
            guard.insert(key.to_vec(), value.to_vec());
        }
        Ok(())
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.data.lock().remove(&key);
        Ok(())
    }
}
