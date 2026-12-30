use super::*;
/// Persistent MPT node reader used for historical proofs.
pub(crate) struct TrieNodeStore {
    pub(crate) store_cache: Arc<StoreCache>,
}

impl TrieNodeStore {
    /// Maps an MPT-internal node key onto its namespaced storage key (inline up to 36 bytes).
    #[inline]
    pub(crate) fn namespaced_key(mpt_key: &[u8]) -> StorageKey {
        StorageKey::from_prefix_and_suffix(STATE_ROOT_STORAGE_ID, PREFIX_TRIE_NODE, mpt_key)
    }

    /// Maps `(prefix, node_hash)` directly onto its namespaced storage key
    /// on the stack (34 bytes inline, zero heap allocation).
    #[inline]
    pub(crate) fn namespaced_node_key(prefix: u8, hash: &neo_primitives::UInt256) -> StorageKey {
        let mut key = [0u8; 1 + 1 + neo_primitives::UINT256_SIZE];
        key[0] = PREFIX_TRIE_NODE;
        key[1] = prefix;
        key[2..].copy_from_slice(hash.as_ref());
        StorageKey::from_slice(STATE_ROOT_STORAGE_ID, &key)
    }

    fn get_with_storage_key(&self, key: &StorageKey) -> Option<Vec<u8>> {
        self.store_cache
            .data_cache()
            .try_get_uncached(key)
            .map(neo_storage::StorageItem::into_bytes)
    }

    fn put_with_storage_key(&self, storage_key: StorageKey, value: Vec<u8>) -> MptResult<()> {
        let item = StorageItem::from_bytes(value);
        let result = if self.store_cache.get(&storage_key).is_some() {
            self.store_cache.data_cache().try_update(storage_key, item)
        } else {
            self.store_cache.data_cache().try_add(storage_key, item)
        };
        result.map_err(|e| MptError::storage(format!("failed to persist MPT node: {e}")))
    }

    fn delete_with_storage_key(&self, storage_key: &StorageKey) -> MptResult<()> {
        if self.store_cache.get(storage_key).is_some() {
            self.store_cache
                .data_cache()
                .try_delete(storage_key)
                .map_err(|e| MptError::storage(format!("failed to delete MPT node: {e}")))?;
        }
        Ok(())
    }
}

impl MptStoreSnapshot for TrieNodeStore {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        Ok(self.get_with_storage_key(&Self::namespaced_key(key)))
    }

    fn try_get_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
    ) -> MptResult<Option<Vec<u8>>> {
        Ok(self.get_with_storage_key(&Self::namespaced_node_key(prefix, hash)))
    }

    fn try_multi_get_nodes(
        &self,
        prefix: u8,
        hashes: &[neo_primitives::UInt256],
    ) -> MptResult<Vec<Option<Vec<u8>>>> {
        let keys: Vec<StorageKey> = hashes
            .iter()
            .map(|hash| Self::namespaced_node_key(prefix, hash))
            .collect();
        Ok(self
            .store_cache
            .data_cache()
            .try_multi_get_uncached(&keys)
            .into_iter()
            .map(|item| item.map(|value| value.value().to_vec()))
            .collect())
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.put_with_storage_key(Self::namespaced_key(&key), value)
    }

    fn put_with_hint_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
        value: Vec<u8>,
        _known_absent_in_store: bool,
    ) -> MptResult<()> {
        self.put_with_storage_key(Self::namespaced_node_key(prefix, hash), value)
    }

    fn put_full_state_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
        value: Vec<u8>,
    ) -> MptResult<()> {
        self.put_with_storage_key(Self::namespaced_node_key(prefix, hash), value)
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.delete_with_storage_key(&Self::namespaced_key(&key))
    }

    fn delete_node(&self, prefix: u8, hash: &neo_primitives::UInt256) -> MptResult<()> {
        self.delete_with_storage_key(&Self::namespaced_node_key(prefix, hash))
    }
}

/// Read-only view of the persisted trie nodes, used to serve state proofs
/// against any historical root.
pub(crate) struct TrieNodeReader<'a> {
    store_cache: &'a StoreCache,
}

impl<'a> TrieNodeReader<'a> {
    /// Wraps a cache over the store so its persisted trie nodes become readable.
    pub(crate) fn new(store_cache: &'a StoreCache) -> Self {
        Self { store_cache }
    }
}

const RAW_NODE_KEY_LEN: usize = std::mem::size_of::<i32>() + 1 + 1 + neo_primitives::UINT256_SIZE;

#[inline]
fn raw_node_key(prefix: u8, hash: &neo_primitives::UInt256) -> Vec<u8> {
    let mut key = Vec::with_capacity(RAW_NODE_KEY_LEN);
    key.extend_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
    key.push(PREFIX_TRIE_NODE);
    key.push(prefix);
    key.extend_from_slice(hash.as_ref());
    key
}

impl MptStoreSnapshot for TrieNodeReader<'_> {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        Ok(self
            .store_cache
            .data_cache()
            .try_get_uncached(&TrieNodeStore::namespaced_key(key))
            .map(neo_storage::StorageItem::into_bytes))
    }

    fn try_get_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
    ) -> MptResult<Option<Vec<u8>>> {
        Ok(self
            .store_cache
            .data_cache()
            .try_get_uncached(&TrieNodeStore::namespaced_node_key(prefix, hash))
            .map(neo_storage::StorageItem::into_bytes))
    }

    fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> MptResult<bool> {
        let storage_key = TrieNodeStore::namespaced_key(key);
        Ok(self
            .store_cache
            .data_cache()
            .with_value_bytes(&storage_key, |bytes| visitor(bytes))
            .is_some())
    }

    fn with_node_bytes(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
        visitor: &mut dyn FnMut(&[u8]),
    ) -> MptResult<bool> {
        let storage_key = TrieNodeStore::namespaced_node_key(prefix, hash);
        Ok(self
            .store_cache
            .data_cache()
            .with_value_bytes(&storage_key, |bytes| visitor(bytes))
            .is_some())
    }

    fn put(&self, _key: Vec<u8>, _value: Vec<u8>) -> MptResult<()> {
        Err(MptError::storage(
            "the state proof node reader is read-only",
        ))
    }

    fn delete(&self, _key: Vec<u8>) -> MptResult<()> {
        Err(MptError::storage(
            "the state proof node reader is read-only",
        ))
    }
}

/// Zero-overhead read-only MPT node reader directly backed by a pinned
/// [`neo_storage::persistence::StoreSnapshot`], bypassing `StoreCache`,
/// `PersistenceDataCache`, and `StorageKey` allocation on every trie hop.
pub(crate) struct DirectSnapshotNodeReader<'a> {
    snapshot: &'a dyn neo_storage::persistence::StoreSnapshot,
}

impl<'a> DirectSnapshotNodeReader<'a> {
    #[inline]
    pub(crate) fn new(snapshot: &'a dyn neo_storage::persistence::StoreSnapshot) -> Self {
        Self { snapshot }
    }
}

impl MptStoreSnapshot for DirectSnapshotNodeReader<'_> {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        let mut out = None;
        let _ = self.with_bytes(key, &mut |bytes| {
            out = Some(bytes.to_vec());
        })?;
        Ok(out)
    }

    fn try_get_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
    ) -> MptResult<Option<Vec<u8>>> {
        let mut out = None;
        let _ = self.with_node_bytes(prefix, hash, &mut |bytes| {
            out = Some(bytes.to_vec());
        })?;
        Ok(out)
    }

    #[inline]
    fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> MptResult<bool> {
        let total = 5 + key.len();
        if total <= 144 {
            let mut buf = [0u8; 144];
            buf[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
            buf[4] = PREFIX_TRIE_NODE;
            buf[5..total].copy_from_slice(key);
            Ok(self.snapshot.with_raw_value_bytes(&buf[..total], visitor))
        } else {
            let mut buf = Vec::with_capacity(total);
            buf.extend_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
            buf.push(PREFIX_TRIE_NODE);
            buf.extend_from_slice(key);
            Ok(self.snapshot.with_raw_value_bytes(&buf, visitor))
        }
    }

    #[inline]
    fn with_node_bytes(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
        visitor: &mut dyn FnMut(&[u8]),
    ) -> MptResult<bool> {
        let mut buf = [0u8; RAW_NODE_KEY_LEN];
        buf[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
        buf[4] = PREFIX_TRIE_NODE;
        buf[5] = prefix;
        buf[6..].copy_from_slice(hash.as_ref());
        Ok(self.snapshot.with_raw_value_bytes(&buf, visitor))
    }

    fn put(&self, _key: Vec<u8>, _value: Vec<u8>) -> MptResult<()> {
        Err(MptError::storage(
            "the state proof node reader is read-only",
        ))
    }

    fn delete(&self, _key: Vec<u8>) -> MptResult<()> {
        Err(MptError::storage(
            "the state proof node reader is read-only",
        ))
    }

    fn verify_path_node_hash_on_load(&self) -> bool {
        false
    }
}

/// Zero-overhead read-only MPT node reader directly backed by a
/// [`neo_storage::persistence::ConsistentRawReader`], avoiding MVCC snapshot
/// registration write locks and per-hop lock acquisitions on in-memory stores.
pub(crate) struct DirectConsistentNodeReader<'a> {
    reader: &'a dyn neo_storage::persistence::ConsistentRawReader,
}

impl<'a> DirectConsistentNodeReader<'a> {
    #[inline]
    pub(crate) fn new(reader: &'a dyn neo_storage::persistence::ConsistentRawReader) -> Self {
        Self { reader }
    }
}

impl MptStoreSnapshot for DirectConsistentNodeReader<'_> {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        let mut out = None;
        let _ = self.with_bytes(key, &mut |bytes| {
            out = Some(bytes.to_vec());
        })?;
        Ok(out)
    }

    fn try_get_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
    ) -> MptResult<Option<Vec<u8>>> {
        let mut out = None;
        let _ = self.with_node_bytes(prefix, hash, &mut |bytes| {
            out = Some(bytes.to_vec());
        })?;
        Ok(out)
    }

    #[inline]
    fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> MptResult<bool> {
        let total = 5 + key.len();
        if total <= 144 {
            let mut buf = [0u8; 144];
            buf[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
            buf[4] = PREFIX_TRIE_NODE;
            buf[5..total].copy_from_slice(key);
            Ok(self.reader.with_raw_bytes(&buf[..total], visitor))
        } else {
            let mut buf = Vec::with_capacity(total);
            buf.extend_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
            buf.push(PREFIX_TRIE_NODE);
            buf.extend_from_slice(key);
            Ok(self.reader.with_raw_bytes(&buf, visitor))
        }
    }

    #[inline]
    fn with_node_bytes(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
        visitor: &mut dyn FnMut(&[u8]),
    ) -> MptResult<bool> {
        let mut buf = [0u8; RAW_NODE_KEY_LEN];
        buf[..4].copy_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
        buf[4] = PREFIX_TRIE_NODE;
        buf[5] = prefix;
        buf[6..].copy_from_slice(hash.as_ref());
        Ok(self.reader.with_raw_bytes(&buf, visitor))
    }

    fn put(&self, _key: Vec<u8>, _value: Vec<u8>) -> MptResult<()> {
        Err(MptError::storage(
            "the state proof node reader is read-only",
        ))
    }

    fn delete(&self, _key: Vec<u8>) -> MptResult<()> {
        Err(MptError::storage(
            "the state proof node reader is read-only",
        ))
    }

    fn verify_path_node_hash_on_load(&self) -> bool {
        false
    }
}

/// Block-scoped MPT writes. All new nodes are staged in the exact snapshot
/// committed by the ledger; previously committed nodes remain readable through
/// the persistent store. No independent cache write can survive a block abort.
pub(super) struct BlockTrieNodeStore<'a> {
    pub(super) persisted: &'a TrieNodeStore,
    pub(super) snapshot: &'a PersistenceDataCache,
}

impl BlockTrieNodeStore<'_> {
    fn get_item(&self, key: &StorageKey) -> Option<StorageItem> {
        // Bypass hot_key_cache so bulk/random MPT node probes never evict hot contract storage keys.
        let item = self.snapshot.try_get_uncached(key);
        if item.is_some() || self.snapshot.has_backing_store() {
            item
        } else {
            // Detached test/embedder snapshots have no persistent read view.
            self.persisted
                .store_cache
                .data_cache()
                .try_get_uncached(key)
        }
    }

    fn get_items(&self, keys: &[StorageKey]) -> Vec<Option<StorageItem>> {
        if self.snapshot.has_backing_store() {
            return self.snapshot.try_multi_get_uncached(keys);
        }
        let mut results = self.snapshot.try_multi_get_uncached(keys);
        let mut miss_indices = Vec::new();
        let mut miss_keys = Vec::new();
        for (idx, item) in results.iter().enumerate() {
            if item.is_none() {
                miss_indices.push(idx);
                miss_keys.push(keys[idx].clone());
            }
        }
        if !miss_keys.is_empty() {
            for (idx, item) in miss_indices.into_iter().zip(
                self.persisted
                    .store_cache
                    .data_cache()
                    .try_multi_get_uncached(&miss_keys),
            ) {
                results[idx] = item;
            }
        }
        results
    }
}

impl MptStoreSnapshot for BlockTrieNodeStore<'_> {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        let storage_key = TrieNodeStore::namespaced_key(key);
        Ok(self
            .get_item(&storage_key)
            .map(neo_storage::StorageItem::into_bytes))
    }

    fn with_bytes(&self, key: &[u8], visitor: &mut dyn FnMut(&[u8])) -> MptResult<bool> {
        let storage_key = TrieNodeStore::namespaced_key(key);
        let mut called = false;
        let found = self
            .snapshot
            .with_value_bytes_unobserved(&storage_key, |bytes| {
                called = true;
                visitor(bytes);
            })
            .is_some();
        if found || self.snapshot.has_backing_store() {
            Ok(called)
        } else {
            Ok(self
                .persisted
                .store_cache
                .data_cache()
                .with_value_bytes_unobserved(&storage_key, |bytes| {
                    visitor(bytes);
                })
                .is_some())
        }
    }

    fn with_node_bytes(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
        visitor: &mut dyn FnMut(&[u8]),
    ) -> MptResult<bool> {
        let storage_key = TrieNodeStore::namespaced_node_key(prefix, hash);
        let found = self
            .snapshot
            .with_value_bytes_unobserved(&storage_key, |bytes| {
                visitor(bytes);
            })
            .is_some();
        if found || self.snapshot.has_backing_store() {
            Ok(found)
        } else {
            Ok(self
                .persisted
                .store_cache
                .data_cache()
                .with_value_bytes_unobserved(&storage_key, |bytes| {
                    visitor(bytes);
                })
                .is_some())
        }
    }

    fn try_get_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
    ) -> MptResult<Option<Vec<u8>>> {
        let storage_key = TrieNodeStore::namespaced_node_key(prefix, hash);
        Ok(self
            .get_item(&storage_key)
            .map(neo_storage::StorageItem::into_bytes))
    }

    fn try_multi_get_nodes(
        &self,
        prefix: u8,
        hashes: &[neo_primitives::UInt256],
    ) -> MptResult<Vec<Option<Vec<u8>>>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut flat = Vec::with_capacity(hashes.len() * RAW_NODE_KEY_LEN);
        for hash in hashes {
            flat.extend_from_slice(&STATE_ROOT_STORAGE_ID.to_le_bytes());
            flat.push(PREFIX_TRIE_NODE);
            flat.push(prefix);
            flat.extend_from_slice(hash.as_ref());
        }
        let raw_slices: Vec<&[u8]> = flat
            .as_chunks::<RAW_NODE_KEY_LEN>()
            .0
            .iter()
            .map(<[u8; RAW_NODE_KEY_LEN]>::as_slice)
            .collect();
        if let Some(results) = self
            .snapshot
            .try_multi_get_raw_uncached_for_state_root(&raw_slices)
        {
            return Ok(results);
        }

        let keys: Vec<StorageKey> = hashes
            .iter()
            .map(|hash| TrieNodeStore::namespaced_node_key(prefix, hash))
            .collect();
        Ok(self
            .get_items(&keys)
            .into_iter()
            .map(|item| item.map(neo_storage::StorageItem::into_bytes))
            .collect())
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.put_storage_key(TrieNodeStore::namespaced_key(&key), value)
    }

    fn put_with_hint_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
        value: Vec<u8>,
        known_absent_in_store: bool,
    ) -> MptResult<()> {
        let storage_key = TrieNodeStore::namespaced_node_key(prefix, hash);
        if !known_absent_in_store {
            return self.put_storage_key(storage_key, value);
        }
        self.snapshot
            .try_add(storage_key, StorageItem::from_bytes(value))
            .map_err(|e| MptError::storage(format!("failed to stage new MPT node: {e}")))
    }

    fn put_full_state_node(
        &self,
        prefix: u8,
        hash: &neo_primitives::UInt256,
        value: Vec<u8>,
    ) -> MptResult<()> {
        self.snapshot
            .try_update_batch_uncached(vec![(
                TrieNodeStore::namespaced_node_key(prefix, hash),
                StorageItem::from_bytes(value),
            )])
            .map_err(|e| MptError::storage(format!("failed to stage full-state MPT node: {e}")))
    }

    fn put_full_state_nodes(
        &self,
        prefix: u8,
        nodes: Vec<(neo_primitives::UInt256, Vec<u8>)>,
    ) -> MptResult<()> {
        self.snapshot
            .stage_bulk_raw_writes_iter(
                nodes
                    .into_iter()
                    .map(|(hash, value)| (raw_node_key(prefix, &hash), value)),
            )
            .map_err(|e| MptError::storage(format!("failed to stage full-state MPT nodes: {e}")))
    }

    fn put_full_state_nodes_draining(
        &self,
        prefix: u8,
        nodes: &mut Vec<(neo_primitives::UInt256, Vec<u8>)>,
    ) -> MptResult<()> {
        self.snapshot
            .stage_bulk_raw_writes_iter(
                nodes
                    .drain(..)
                    .map(|(hash, value)| (raw_node_key(prefix, &hash), value)),
            )
            .map_err(|e| MptError::storage(format!("failed to stage full-state MPT nodes: {e}")))
    }

    fn put_full_state_nodes_encoded(
        &self,
        prefix: u8,
        nodes: &neo_mpt::MptEncodedNodes,
    ) -> MptResult<()> {
        let id_bytes = STATE_ROOT_STORAGE_ID.to_le_bytes();
        let key_prefix = [
            id_bytes[0],
            id_bytes[1],
            id_bytes[2],
            id_bytes[3],
            PREFIX_TRIE_NODE,
            prefix,
        ];
        self.snapshot
            .stage_bulk_raw_prefixed_nodes(
                &key_prefix,
                nodes.total_value_bytes(),
                nodes
                    .iter()
                    .map(|(hash, value)| (hash.as_ref().as_slice(), value)),
            )
            .map_err(|e| MptError::storage(format!("failed to stage full-state MPT nodes: {e}")))
    }

    fn put_path_nodes_encoded(&self, nodes: &neo_mpt::MptEncodedPathNodes) -> MptResult<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        let id_bytes = STATE_ROOT_STORAGE_ID.to_le_bytes();
        let key_prefix = [
            id_bytes[0],
            id_bytes[1],
            id_bytes[2],
            id_bytes[3],
            PREFIX_TRIE_NODE,
        ];
        self.snapshot
            .stage_bulk_raw_prefixed_nodes(&key_prefix, nodes.total_bytes(), nodes.iter())
            .map_err(|e| MptError::storage(format!("failed to stage path MPT nodes: {e}")))
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.delete_storage_key(TrieNodeStore::namespaced_key(&key))
    }

    fn delete_node(&self, prefix: u8, hash: &neo_primitives::UInt256) -> MptResult<()> {
        self.delete_storage_key(TrieNodeStore::namespaced_node_key(prefix, hash))
    }

    fn verify_path_node_hash_on_load(&self) -> bool {
        false
    }
}

impl BlockTrieNodeStore<'_> {
    fn put_storage_key(&self, storage_key: StorageKey, value: Vec<u8>) -> MptResult<()> {
        let item = StorageItem::from_bytes(value);
        let result = if self.get_item(&storage_key).is_some() {
            self.snapshot.try_update(storage_key, item)
        } else {
            self.snapshot.try_add(storage_key, item)
        };
        result.map_err(|e| MptError::storage(format!("failed to stage MPT node: {e}")))
    }

    fn delete_storage_key(&self, storage_key: StorageKey) -> MptResult<()> {
        self.snapshot
            .delete_unchecked(storage_key)
            .map_err(|e| MptError::storage(format!("failed to stage MPT deletion: {e}")))?;
        Ok(())
    }
}

/// Maximum compact MPT nodes retained by each state-service store.
///
/// This is deliberately store-scoped rather than process-global: independent
/// chains cannot share entries, and a restart always begins with a cold cache.
pub(super) const STATE_ROOT_NODE_CACHE_CAPACITY: usize = 262_144;

/// Observation-only snapshot of a state-service store's compact-node cache.
///
/// `Default` is the zero snapshot a caller uses when the state service is not
/// registered; `enabled` distinguishes that from a registered but idle cache.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StateRootNodeCacheStats {
    /// Whether the bounded MPT node cache is enabled.
    pub enabled: bool,
    /// Configured capacity of the bounded node cache.
    pub capacity: usize,
    /// Number of entries currently stored in the bounded node cache.
    pub entries: usize,
    /// Total node-cache hits observed.
    pub hits: u64,
    /// Total node-cache misses observed.
    pub misses: u64,
    /// Node-cache hit rate as a percentage (`0.0..=100.0`).
    pub hit_rate_percent: f32,
    /// Resolved nodes reachable from the committed warm root, excluding hash stubs.
    pub warm_root_nodes: usize,
    /// Owned-node and buffer estimate; excludes allocator, Arc and lock overhead.
    pub warm_root_estimated_bytes: usize,
}
