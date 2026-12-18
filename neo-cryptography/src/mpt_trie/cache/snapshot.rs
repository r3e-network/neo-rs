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

/// Abstraction over the persistence snapshot used by the trie cache.
pub trait MptStoreSnapshot: Send + Sync {
    /// Retrieves the serialized node associated with the specified key.
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>>;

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

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.data.lock().remove(&key);
        Ok(())
    }
}
