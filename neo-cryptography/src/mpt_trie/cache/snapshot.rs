use super::super::error::MptResult;
use super::global_cache::key_with_prefix;
use neo_primitives::UInt256;
use parking_lot::Mutex;
use std::collections::HashMap;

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

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.data.lock().insert(key, value);
        Ok(())
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.data.lock().remove(&key);
        Ok(())
    }
}
