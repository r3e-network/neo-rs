#![allow(dead_code, unused_imports)]

use crate::mpt_trie::{
    MptCache, MptResult, MptStoreSnapshot, NODE_KEY_PREFIX, Node, NodeType, Trie, node_key,
};
use neo_primitives::UInt256;
use neo_primitives::codec::{BinaryWriter, MemoryReader, Serializable};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
// ============================================================================
// Property-based tests using proptest
// ============================================================================

use proptest::prelude::*;

mod part_1;
mod part_2;
mod part_3;

/// Helper trait to provide to_array method for serialization
pub(super) trait SerializableExt: Serializable {
    fn to_array(&self) -> neo_primitives::codec::IoResult<Vec<u8>> {
        let mut writer = BinaryWriter::new();
        self.serialize(&mut writer)?;
        Ok(writer.into_bytes())
    }
}

impl<T: Serializable> SerializableExt for T {}

/// Mock store for testing - matches C# MemoryStore
pub(crate) struct MockStore {
    pub(super) data: Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>>,
}

impl MockStore {
    pub(crate) fn new() -> Self {
        Self {
            data: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(super) fn get_data(&self) -> HashMap<Vec<u8>, Vec<u8>> {
        self.data.lock().clone()
    }
}

impl MptStoreSnapshot for MockStore {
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

pub(super) fn serialize_child(node: &Node) -> Vec<u8> {
    let mut writer = BinaryWriter::new();
    node.serialize_as_child(&mut writer).unwrap();
    writer.into_bytes()
}

pub(super) fn deserialize_node(data: &[u8]) -> Node {
    let mut reader = MemoryReader::new(data);
    Node::deserialize(&mut reader).unwrap()
}

// Helper functions matching Helper.cs
pub(super) fn prepare_mpt_node1() -> Node {
    Node::new_hash(UInt256::zero())
}

pub(super) fn prepare_mpt_node2() -> Node {
    Node::new_leaf(vec![0x12, 0x34])
}

pub(super) fn prepare_mpt_node3() -> Node {
    let mut branch = Node::new_branch();
    branch.set_child(1, prepare_mpt_node1());
    branch.set_child(2, prepare_mpt_node2());
    branch
}

/// Generate valid MPT keys (non-empty byte vectors)
pub(super) fn valid_key() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 1..=32)
}

/// Generate valid MPT values (non-empty, under MAX_VALUE_LENGTH)
pub(super) fn valid_value() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 0..=1024)
}

/// Generate a collection of key-value pairs with unique keys.
///
/// The tested operations are defined over a map. Generating duplicate keys
/// made the properties compare a deleted/overwritten key with a stale
/// expected value, producing false positives (proptest shrank to two
/// identical entries).
pub(super) fn key_value_pairs() -> impl Strategy<Value = Vec<(Vec<u8>, Vec<u8>)>> {
    prop::collection::vec((valid_key(), valid_value()), 1..=20).prop_map(|pairs| {
        let mut unique: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for (key, value) in pairs {
            if let Some(existing) = unique.iter_mut().find(|(candidate, _)| *candidate == key) {
                existing.1 = value;
            } else {
                unique.push((key, value));
            }
        }
        unique
    })
}

proptest! {
    #[test]
    fn prop_get_put_consistency(key in valid_key(), value in valid_value()) {
        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        trie.put(&key, &value).unwrap();
        let result = trie.get(&key).unwrap();

        prop_assert_eq!(result, Some(value));
    }

    #[test]
    fn prop_delete_get_consistency(key in valid_key(), value in valid_value()) {
        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        trie.put(&key, &value).unwrap();
        let deleted = trie.delete(&key).unwrap();
        let result = trie.get(&key).unwrap();

        prop_assert!(deleted);
        prop_assert_eq!(result, None);
    }

    #[test]
    fn prop_update_idempotence(key in valid_key(), value in valid_value()) {
        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        trie.put(&key, &value).unwrap();
        let hash1 = trie.root_hash();

        trie.put(&key, &value).unwrap();
        let hash2 = trie.root_hash();

        prop_assert_eq!(hash1, hash2);
    }

    #[test]
    fn prop_insertion_order_independence(pairs in key_value_pairs()) {
        // Ensure all keys are unique
        let mut unique_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut seen_keys = std::collections::HashSet::new();
        for (k, v) in pairs {
            if seen_keys.insert(k.clone()) {
                unique_pairs.push((k, v));
            }
        }

        if unique_pairs.len() < 2 {
            return Ok(());
        }

        // Insert in original order
        let store1 = Arc::new(MockStore::new());
        let mut trie1 = Trie::new(store1, None, false);
        for (k, v) in &unique_pairs {
            trie1.put(k, v).unwrap();
        }
        let hash1 = trie1.root_hash();

        // Insert in reverse order
        let store2 = Arc::new(MockStore::new());
        let mut trie2 = Trie::new(store2, None, false);
        for (k, v) in unique_pairs.iter().rev() {
            trie2.put(k, v).unwrap();
        }
        let hash2 = trie2.root_hash();

        prop_assert_eq!(hash1, hash2);
    }

    #[test]
    fn prop_persistence_after_commit(pairs in key_value_pairs()) {
        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store.clone(), None, false);

        for (k, v) in &pairs {
            trie.put(k, v).unwrap();
        }

        trie.commit().unwrap();
        let root_hash = trie.root_hash();

        // Create new trie from same root
        let mut trie2 = Trie::new(store, root_hash, false);

        // Verify all values are retrievable
        for (k, v) in &pairs {
            let result = trie2.get(k).unwrap();
            prop_assert_eq!(result, Some(v.clone()));
        }
    }

    #[test]
    fn prop_empty_trie_no_root(key in valid_key()) {
        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        prop_assert_eq!(trie.root_hash(), None);

        // After delete of non-existent key, still empty
        let _ = trie.delete(&key);
        prop_assert_eq!(trie.root_hash(), None);
    }

    #[test]
    fn prop_delete_all_returns_empty(pairs in key_value_pairs()) {
        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        // Insert all pairs
        for (k, v) in &pairs {
            trie.put(k, v).unwrap();
        }

        prop_assert!(trie.root_hash().is_some());

        // Delete all keys
        for (k, _) in &pairs {
            trie.delete(k).unwrap();
        }

        // Trie should be empty
        prop_assert_eq!(trie.root_hash(), None);
    }

    #[test]
    fn prop_overwrite_preserves_other_keys(
        key1 in valid_key(),
        key2 in valid_key(),
        value1 in valid_value(),
        value2 in valid_value(),
        value3 in valid_value()
    ) {
        if key1 == key2 {
            return Ok(());
        }

        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        trie.put(&key1, &value1).unwrap();
        trie.put(&key2, &value2).unwrap();

        // Overwrite key1
        trie.put(&key1, &value3).unwrap();

        // key2 should still have original value
        let result = trie.get(&key2).unwrap();
        prop_assert_eq!(result, Some(value2));

        // key1 should have new value
        let result = trie.get(&key1).unwrap();
        prop_assert_eq!(result, Some(value3));
    }

    #[test]
    fn prop_partial_delete_preserves_others(pairs in key_value_pairs()) {
        if pairs.len() < 2 {
            return Ok(());
        }

        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        // Insert all pairs
        for (k, v) in &pairs {
            trie.put(k, v).unwrap();
        }

        // Delete first key
        let (delete_key, _) = &pairs[0];
        trie.delete(delete_key).unwrap();

        // Verify remaining keys are intact
        for (k, v) in pairs.iter().skip(1) {
            let result = trie.get(k).unwrap();
            prop_assert_eq!(result, Some(v.clone()));
        }

        // Deleted key should not be found
        let result = trie.get(delete_key).unwrap();
        prop_assert_eq!(result, None);
    }

    #[test]
    fn prop_root_hash_changes_on_modification(
        key in valid_key(),
        value1 in valid_value(),
        value2 in valid_value()
    ) {
        if value1 == value2 {
            return Ok(());
        }

        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        trie.put(&key, &value1).unwrap();
        let hash1 = trie.root_hash();

        trie.put(&key, &value2).unwrap();
        let hash2 = trie.root_hash();

        prop_assert_ne!(hash1, hash2);
    }

    #[test]
    fn prop_delete_nonexistent_is_noop(key in valid_key()) {
        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        let deleted = trie.delete(&key).unwrap();
        prop_assert!(!deleted);
        prop_assert_eq!(trie.root_hash(), None);
    }

    #[test]
    fn prop_node_hash_determinism(value in valid_value()) {
        let node1 = Node::new_leaf(value.clone());
        let node2 = Node::new_leaf(value);

        prop_assert_eq!(node1.hash(), node2.hash());
    }

    #[test]
    fn prop_extension_requires_nonempty_key(value in valid_value()) {
        let leaf = Node::new_leaf(value);
        let result = Node::new_extension(vec![], leaf);

        prop_assert!(result.is_err());
    }

    #[test]
    fn prop_serialization_roundtrip_leaf(value in valid_value()) {
        let node = Node::new_leaf(value.clone());
        let node_hash = node.hash();
        let serialized = node.to_array().unwrap();
        let deserialized = deserialize_node(&serialized);

        prop_assert_eq!(node.node_type, deserialized.node_type);
        prop_assert_eq!(node.value(), deserialized.value());
        prop_assert_eq!(node_hash, deserialized.hash());
    }

    #[test]
    fn prop_cache_resolve_consistency(value in valid_value()) {
        let store = Arc::new(MockStore::new());
        let mut cache = MptCache::new(store, NODE_KEY_PREFIX);

        let leaf = Node::new_leaf(value.clone());
        let hash = leaf.hash();
        cache.put_node(leaf.clone()).unwrap();

        let resolved = cache.resolve(&hash).unwrap();
        prop_assert!(resolved.is_some());
        let resolved_node = resolved.unwrap();
        prop_assert_eq!(resolved_node.value(), value.as_slice());
    }

    #[test]
    fn prop_trie_deterministic_hash(pairs in key_value_pairs()) {
        let store1 = Arc::new(MockStore::new());
        let mut trie1 = Trie::new(store1, None, false);

        let store2 = Arc::new(MockStore::new());
        let mut trie2 = Trie::new(store2, None, false);

        for (k, v) in &pairs {
            trie1.put(k, v).unwrap();
            trie2.put(k, v).unwrap();
        }

        prop_assert_eq!(trie1.root_hash(), trie2.root_hash());
    }

    #[test]
    fn prop_key_prefix_independence(
        prefix in prop::collection::vec(any::<u8>(), 1..=10),
        suffix1 in prop::collection::vec(any::<u8>(), 1..=10),
        suffix2 in prop::collection::vec(any::<u8>(), 1..=10),
        value1 in valid_value(),
        value2 in valid_value()
    ) {
        if suffix1 == suffix2 {
            return Ok(());
        }

        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store, None, false);

        let mut key1 = prefix.clone();
        key1.extend_from_slice(&suffix1);

        let mut key2 = prefix;
        key2.extend_from_slice(&suffix2);

        trie.put(&key1, &value1).unwrap();
        trie.put(&key2, &value2).unwrap();

        prop_assert_eq!(trie.get(&key1).unwrap(), Some(value1));
        prop_assert_eq!(trie.get(&key2).unwrap(), Some(value2));
    }

    #[test]
    fn prop_commit_preserves_data(pairs in key_value_pairs()) {
        let store = Arc::new(MockStore::new());
        let mut trie = Trie::new(store.clone(), None, false);

        for (k, v) in &pairs {
            trie.put(k, v).unwrap();
        }

        let hash_before = trie.root_hash();
        trie.commit().unwrap();
        let hash_after = trie.root_hash();

        prop_assert_eq!(hash_before, hash_after);

        // Verify all values still retrievable
        for (k, v) in &pairs {
            let result = trie.get(k).unwrap();
            prop_assert_eq!(result, Some(v.clone()));
        }
    }
}

pub(super) struct HintRecordingStore {
    pub(super) data: Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>>,
    pub(super) writes: Arc<Mutex<Vec<(Vec<u8>, bool)>>>,
    pub(super) reads: std::sync::atomic::AtomicUsize,
}

impl HintRecordingStore {
    pub(super) fn new() -> Self {
        Self {
            data: Arc::new(Mutex::new(HashMap::new())),
            writes: Arc::new(Mutex::new(Vec::new())),
            reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl MptStoreSnapshot for HintRecordingStore {
    fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.data.lock().get(key).cloned())
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> MptResult<()> {
        self.data.lock().insert(key, value);
        Ok(())
    }

    fn put_with_hint(
        &self,
        key: Vec<u8>,
        value: Vec<u8>,
        known_absent_in_store: bool,
    ) -> MptResult<()> {
        self.writes
            .lock()
            .push((key.clone(), known_absent_in_store));
        self.put(key, value)
    }

    fn delete(&self, key: Vec<u8>) -> MptResult<()> {
        self.data.lock().remove(&key);
        Ok(())
    }
}

/// Builds a trie holding 3000 committed entries, reopened from its root.
pub(super) fn seeded_three_thousand_key_trie(
    store: Arc<MockStore>,
    full_state: bool,
) -> Trie<MockStore> {
    let mut trie = Trie::new_with_node_cache(store.clone(), None, full_state, None);
    for index in 0..3000u32 {
        trie.put(format!("{index:08x}").as_bytes(), &index.to_le_bytes())
            .unwrap();
    }
    trie.commit_with_parallelism(true).unwrap();
    let root = trie.root_hash();
    drop(trie);
    Trie::new_with_node_cache(store, root, full_state, None)
}

#[test]
fn trie_accepts_csharp_empty_root_hash_as_empty_trie() {
    let store = Arc::new(MockStore::new());
    let empty_hash = Trie::<MockStore>::empty_root_hash();
    assert_eq!(empty_hash, crate::mpt_trie::Node::new().hash());

    let mut trie = Trie::new(store.clone(), Some(empty_hash), true);
    assert_eq!(trie.root_hash(), None);
    assert_eq!(trie.get(b"missing").unwrap(), None);
    trie.put(b"k", b"v").unwrap();
    assert_eq!(trie.get(b"k").unwrap(), Some(b"v".to_vec()));

    let mut trie_cached = Trie::new_with_node_cache(store, Some(empty_hash), true, None);
    assert_eq!(trie_cached.root_hash(), None);
    assert_eq!(trie_cached.get(b"missing").unwrap(), None);
}
