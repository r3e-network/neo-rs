#![allow(unused_imports)]

use super::*;
use crate::{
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

#[test]
fn leaf_and_extension_fast_serialization_matches_canonical_writer() {
    let mut branch = Node::new_branch();
    branch.set_child(1, Node::new_leaf(vec![0x11, 0x22]));
    branch.set_child(9, Node::new_leaf(vec![0x33; 300]));

    let cases = vec![
        Node::new_leaf(Vec::new()),
        Node::new_leaf(vec![0xAB; 5]),
        Node::new_leaf(vec![0xCD; 0xFD]),
        Node::new_leaf(vec![0xEF; 0x105]),
        Node::new_extension(vec![0x01, 0x02], Node::new_leaf(vec![0x42])).unwrap(),
        Node::new_extension(
            vec![0x03],
            Node::new_hash(UInt256::from_bytes(&[0x77; 32]).unwrap()),
        )
        .unwrap(),
        Node::new_extension(vec![0x04; 3], Node::new()).unwrap(),
        Node::new_extension(vec![0x05, 0x06, 0x07], branch).unwrap(),
    ];

    for node in &cases {
        let fast = node.to_array_without_reference().unwrap();
        let writer_bytes = node.to_array_without_reference_via_writer(None).unwrap();
        assert_eq!(fast, writer_bytes, "mismatch for {:?}", node.node_type);
    }
}

#[test]
fn encode_lookup_key_boundaries_and_extension_split_roundtrip() {
    let store = Arc::new(MockStore::new());
    let mut trie = Trie::new(store, None, false);

    assert!(trie.get(&[]).is_err());
    let max_bytes = vec![0x5Au8; crate::node::MAX_KEY_LENGTH / 2];
    trie.put(&max_bytes, b"max-ok").unwrap();
    assert_eq!(trie.get(&max_bytes).unwrap(), Some(b"max-ok".to_vec()));

    let too_long = vec![0x5Au8; (crate::node::MAX_KEY_LENGTH / 2) + 1];
    assert!(trie.get(&too_long).is_err());
    assert!(trie.put(&too_long, b"bad").is_err());

    // Exercise ExtensionNode splits at prefix_len == 0, 1, and > 1, plus path == prefix
    trie.put(&[0xAA, 0xBB, 0xCC], b"v1").unwrap();
    trie.put(&[0xAA, 0xBB, 0xDD], b"v2").unwrap();
    trie.put(&[0xAA, 0xBB], b"prefix-exact").unwrap();
    trie.put(&[0x12, 0x34], b"root-split").unwrap();

    assert_eq!(trie.get(&[0xAA, 0xBB, 0xCC]).unwrap(), Some(b"v1".to_vec()));
    assert_eq!(trie.get(&[0xAA, 0xBB, 0xDD]).unwrap(), Some(b"v2".to_vec()));
    assert_eq!(
        trie.get(&[0xAA, 0xBB]).unwrap(),
        Some(b"prefix-exact".to_vec())
    );
    assert_eq!(
        trie.get(&[0x12, 0x34]).unwrap(),
        Some(b"root-split".to_vec())
    );
}

#[test]
fn compact_node_layout_and_lockfree_hash_stub() {
    assert!(
        std::mem::size_of::<Node>() <= 112,
        "Node size grew unexpectedly: {} bytes",
        std::mem::size_of::<Node>()
    );

    let stub_hash = UInt256::from_bytes(&[0x5A; 32]).unwrap();
    let mut stub = Node::new_hash(stub_hash);
    assert_eq!(stub.try_hash().unwrap(), stub_hash);
    stub.set_dirty();
    assert_eq!(stub.try_hash().unwrap(), stub_hash);
    assert_eq!(stub.clone().hash(), stub_hash);

    let mut branch = Node::new_branch();
    let leaf = Node::new_leaf(vec![1, 2, 3]);
    let leaf_hash = leaf.try_hash().unwrap();
    branch.set_child(0, leaf);
    let branch_hash = branch.try_hash().unwrap();
    let cached = branch.to_cached_node(branch_hash);
    assert_eq!(cached.children()[0].as_ref().unwrap().hash(), leaf_hash);
    assert_eq!(cached.hash(), branch_hash);
}

#[test]
fn prefetch_paths_coalesces_cold_nodes_and_preserves_root() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct CountingSpyStore {
        data: parking_lot::Mutex<HashMap<Vec<u8>, Vec<u8>>>,
        single_gets: AtomicUsize,
        multi_gets: AtomicUsize,
        multi_get_keys: AtomicUsize,
    }

    impl MptStoreSnapshot for CountingSpyStore {
        fn try_get(&self, key: &[u8]) -> MptResult<Option<Vec<u8>>> {
            self.single_gets.fetch_add(1, Ordering::Relaxed);
            Ok(self.data.lock().get(key).cloned())
        }

        fn try_multi_get_nodes(
            &self,
            prefix: u8,
            hashes: &[UInt256],
        ) -> MptResult<Vec<Option<Vec<u8>>>> {
            self.multi_gets.fetch_add(1, Ordering::Relaxed);
            self.multi_get_keys
                .fetch_add(hashes.len(), Ordering::Relaxed);
            let data = self.data.lock();
            Ok(hashes
                .iter()
                .map(|hash| {
                    let mut key = Vec::with_capacity(1 + 32);
                    key.push(prefix);
                    key.extend_from_slice(hash.as_ref());
                    data.get(&key).cloned()
                })
                .collect())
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

    let spy = Arc::new(CountingSpyStore::default());
    let mut baseline = Trie::new_with_node_cache(Arc::clone(&spy), None, true, None);
    for i in 0..16u8 {
        baseline.put(&[0x10, i, 0xAA], &[i]).unwrap();
    }
    baseline.commit().unwrap();
    let initial_root = baseline.root_hash().unwrap();

    let updates: Vec<([u8; 3], [u8; 1])> = (0..16u8)
        .map(|i| ([0x10, i, 0xAA], [i.wrapping_add(100)]))
        .collect();

    // Reference trie without prefetching
    let mut unprefetched =
        Trie::new_with_node_cache(Arc::clone(&spy), Some(initial_root), true, None);
    for (k, v) in &updates {
        unprefetched.put(k, v).unwrap();
    }
    unprefetched.commit().unwrap();
    let expected_root = unprefetched.root_hash().unwrap();

    // Cold trie with prefetch_paths enabled
    spy.single_gets.store(0, Ordering::Relaxed);
    spy.multi_gets.store(0, Ordering::Relaxed);
    spy.multi_get_keys.store(0, Ordering::Relaxed);

    let mut prefetched =
        Trie::new_with_node_cache(Arc::clone(&spy), Some(initial_root), true, None);
    let key_slices: Vec<&[u8]> = updates.iter().map(|(k, _)| k.as_slice()).collect();
    prefetched.prefetch_paths(&key_slices).unwrap();
    assert!(spy.multi_gets.load(Ordering::Relaxed) >= 1);
    assert!(spy.multi_get_keys.load(Ordering::Relaxed) >= 2);

    let single_before_puts = spy.single_gets.load(Ordering::Relaxed);
    for (k, v) in &updates {
        prefetched.put(k, v).unwrap();
    }
    assert_eq!(
        spy.single_gets.load(Ordering::Relaxed),
        single_before_puts,
        "all updates must hit in-memory nodes populated by prefetch_paths"
    );
    prefetched.commit().unwrap();
    assert_eq!(prefetched.root_hash().unwrap(), expected_root);
}

#[test]
fn node_deserialize_rejects_empty_extension_and_deep_nesting_and_find_limited_caps() {
    use crate::node_type::NodeType;
    use neo_primitives::codec::{MemoryReader, Serializable};

    // Empty extension node key: type=Extension, varint(0), Empty, ref(1)
    let bad_ext = [
        NodeType::ExtensionNode as u8,
        0x00,
        NodeType::Empty as u8,
        0x01,
    ];
    assert!(Node::deserialize(&mut MemoryReader::new(&bad_ext)).is_err());

    // Deeply nested extension chain beyond MAX_NODE_DESERIALIZE_DEPTH must fail cleanly.
    let depth = crate::node::MAX_NODE_DESERIALIZE_DEPTH + 2;
    let mut deep = Vec::with_capacity(depth * 3 + 2);
    for _ in 0..depth {
        deep.extend_from_slice(&[NodeType::ExtensionNode as u8, 0x01, 0x00]); // Extension key=[0x00]
    }
    deep.push(NodeType::Empty as u8);
    assert!(Node::deserialize(&mut MemoryReader::new(&deep)).is_err());

    let store = Arc::new(crate::MemorySnapshot::new());
    let mut trie = Trie::new(store, None, true);
    for i in 0u8..5 {
        trie.put(&[0xAA, i], &[i]).unwrap();
    }
    let limited = trie.find_limited(&[0xAA], None, Some(2)).unwrap();
    assert_eq!(limited.len(), 2);
    assert_eq!(trie.find_limited(&[0xAA], None, Some(0)).unwrap().len(), 0);
}

#[test]
fn apply_sorted_owned_batch_matches_sequential_puts_and_deletes_bit_for_bit() {
    let mut initial_items: Vec<(Vec<u8>, Option<Vec<u8>>)> = (0u32..2_000)
        .map(|i| {
            let mut key = Vec::with_capacity(25);
            key.extend_from_slice(&(-5i32).to_le_bytes());
            key.push(0x14);
            key.extend_from_slice(&i.to_be_bytes());
            key.extend_from_slice(&[0xAB; 16]);
            if i % 10 == 0 {
                key.push((i & 0xFF) as u8);
            }
            (key, Some(vec![(i & 0xFF) as u8; 8]))
        })
        .collect();
    initial_items.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let seq_store = Arc::new(crate::MemorySnapshot::new());
    let mut seq_trie = Trie::new_with_node_cache(Arc::clone(&seq_store), None, true, None);
    for (k, v) in &initial_items {
        seq_trie.put(k, v.as_ref().unwrap()).unwrap();
    }
    seq_trie.commit().unwrap();
    let expected_root1 = seq_trie.root_hash().unwrap();

    for parallel in [false, true] {
        let batch_store = Arc::new(crate::MemorySnapshot::new());
        let mut batch_trie = Trie::new_with_node_cache(Arc::clone(&batch_store), None, true, None);
        batch_trie
            .apply_sorted_owned_batch(initial_items.clone(), parallel)
            .unwrap();
        batch_trie.commit().unwrap();
        assert_eq!(batch_trie.root_hash().unwrap(), expected_root1);
    }

    // Incremental wave over dehydrated root: overwrites, new inserts, existing deletes, and absent deletes.
    let mut delta: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
    for i in (0u32..2_000).step_by(3) {
        let mut key = initial_items[i as usize].0.clone();
        if i % 6 == 0 {
            delta.push((key, None));
        } else {
            delta.push((key, Some(vec![0xCD; 12])));
        }
        if i % 9 == 0 {
            key = (-5i32).to_le_bytes().to_vec();
            key.push(0x14);
            key.extend_from_slice(&(i + 10_000).to_be_bytes());
            delta.push((key, Some(vec![0xEF; 4])));
        }
    }
    let mut absent_key = (-5i32).to_le_bytes().to_vec();
    absent_key.push(0x99);
    delta.push((absent_key, None));
    delta.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    delta.dedup_by(|a, b| a.0 == b.0);

    let mut seq_inc =
        Trie::new_with_node_cache(Arc::clone(&seq_store), Some(expected_root1), true, None);
    for (k, v) in &delta {
        match v {
            Some(val) => seq_inc.put(k, val).unwrap(),
            None => {
                let _ = seq_inc.delete(k).unwrap();
            }
        }
    }
    seq_inc.commit().unwrap();
    let expected_root2 = seq_inc.root_hash().unwrap();

    for parallel in [false, true] {
        let mut batch_inc =
            Trie::new_with_node_cache(Arc::clone(&seq_store), Some(expected_root1), true, None);
        batch_inc
            .apply_sorted_owned_batch(delta.clone(), parallel)
            .unwrap();
        batch_inc.commit().unwrap();
        assert_eq!(batch_inc.root_hash().unwrap(), expected_root2);
    }
}

#[test]
fn test_idempotent_leaf_no_dirty() {
    let store = Arc::new(crate::MemorySnapshot::new());
    let mut trie = Trie::new(store, None, true);
    trie.put(&[0x01, 0x02], &[0xAA]).unwrap();
    trie.commit().unwrap();
    assert!(!trie.root().is_dirty());
    trie.put(&[0x01, 0x02], &[0xAA]).unwrap();
    assert!(!trie.root().is_dirty());
}
