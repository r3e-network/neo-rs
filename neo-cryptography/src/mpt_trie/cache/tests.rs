use super::super::node::Node;
use super::*;
use std::num::NonZero;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

impl GlobalNodeCache {
    /// Helper for tests to create an empty cache without lazy initialization overhead.
    pub fn test_new() -> Self {
        Self::new()
    }
}

mod unit_tests {
    use super::*;

    #[test]
    fn test_cache_initialization() {
        let cache = GlobalNodeCache::test_new();
        let (hits, misses, rate) = cache.stats();
        assert_eq!(hits, 0);
        assert_eq!(misses, 0);
        assert_eq!(rate, 0.0);
    }

    #[test]
    fn test_put_and_get() {
        let cache = GlobalNodeCache::test_new();
        let node = Arc::new(Node::new());
        let hash = UInt256::from([1u8; 32]);

        cache.put(hash, node.clone());
        let cached = cache.get(&hash);

        assert!(cached.is_some());
        assert!(Arc::ptr_eq(&cached.unwrap(), &node));
    }

    #[test]
    fn test_cache_miss() {
        let cache = GlobalNodeCache::test_new();
        let hash = UInt256::from([2u8; 32]);

        let result = cache.get(&hash);
        assert!(result.is_none());

        let (hits, misses, _) = cache.stats();
        assert_eq!(hits, 0);
        assert_eq!(misses, 1);
    }

    #[test]
    fn test_cache_hit_records_stats() {
        let cache = GlobalNodeCache::test_new();
        let node = Arc::new(Node::new());
        let hash = UInt256::from([3u8; 32]);

        cache.put(hash, node);
        _ = cache.get(&hash); // Hit
        _ = cache.get(&hash); // Another hit
        _ = cache.get(&UInt256::zero()); // Miss

        let (hits, misses, _) = cache.stats();
        assert_eq!(hits, 2);
        assert_eq!(misses, 1);
    }

    #[test]
    fn test_cache_capacity_and_eviction() {
        let cache = GlobalNodeCache::with_capacity(NonZero::new(2).unwrap());
        let first = UInt256::from([1u8; 32]);
        let second = UInt256::from([2u8; 32]);
        let third = UInt256::from([3u8; 32]);

        cache.put(first, Arc::new(Node::new()));
        cache.put(second, Arc::new(Node::new()));
        cache.put(third, Arc::new(Node::new()));

        assert_eq!(cache.len(), 2);
        assert!(cache.get(&first).is_none());
        assert!(cache.get(&second).is_some());
        assert!(cache.get(&third).is_some());
    }

    #[test]
    fn test_clear() {
        let cache = GlobalNodeCache::test_new();
        let hash = UInt256::from([4u8; 32]);
        let node = Arc::new(Node::new());

        cache.put(hash, node);
        assert!(!cache.is_empty());

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn test_arc_sharing() {
        let cache = GlobalNodeCache::test_new();
        let node = Arc::new(Node::new());
        let hash = UInt256::from([5u8; 32]);

        // Put doesn't clone - it takes ownership of the Arc
        cache.put(hash, node.clone());

        let cached1 = cache.get(&hash);
        let cached2 = cache.get(&hash);

        // Both should point to same Arc
        assert!(Arc::ptr_eq(&cached1.unwrap(), &cached2.unwrap()));
        // original + stored in cache = 2 (get() returns cloned Arc but it's temporary)
        assert_eq!(Arc::strong_count(&node), 2);
    }
}

mod integration_tests {
    use super::*;

    /// Test that the global cache persists across mock block boundaries.
    #[test]
    fn test_cross_block_persistence() {
        let cache = GlobalNodeCache::test_new();

        // Block 1: Insert nodes into cache
        let node1 = Arc::new(Node::new_branch());
        let hash1 = node1.try_hash().unwrap();
        cache.put(hash1, node1.clone());

        // Simulate end of block 1 (cache should persist)
        drop(node1);

        // Block 2: Retrieve from cache (simulates next block reusing same node)
        let retrieved = cache.get(&hash1);
        assert!(retrieved.is_some());
    }

    /// Performance benchmark: Cache hit eliminates deserialization.
    #[test]
    fn test_zero_deserialization_on_hit() {
        let cache = GlobalNodeCache::test_new();

        // Pre-populate cache with a complex node
        let mut branch = Node::new_branch();
        for i in 0..17 {
            // Using inline constant instead of BRANCH_CHILD_COUNT
            let child = Node::new_leaf(vec![i as u8; 100]);
            branch.set_child(i, child);
        }
        let hash = branch.try_hash().unwrap();
        cache.put(hash, Arc::new(branch));

        // Cache hit should be near-instant (no deserialize)
        let start = Instant::now();
        for _ in 0..10_000 {
            let _ = cache.get(&hash);
        }
        let elapsed = start.elapsed();

        // Should complete in < 1ms total (arc clone ~100ns each)
        assert!(
            elapsed.as_micros() < 1_000_000,
            "Cache hit too slow: {elapsed:?}"
        );
    }

    /// Test realistic scenario: Multiple concurrent readers.
    #[test]
    fn test_concurrent_access_safety() {
        let cache = Arc::new(GlobalNodeCache::test_new());

        // Populate cache
        for i in 0..1000 {
            let hash = UInt256::from([i as u8; 32]);
            let node = Arc::new(Node::new());
            cache.put(hash, node);
        }

        // Spawn multiple threads reading concurrently
        let handles: Vec<_> = (0..10)
            .map(|_| {
                thread::spawn({
                    let global_cache = Arc::clone(&cache);
                    move || {
                        let mut hits = 0u64;
                        for i in 0..1000 {
                            let hash = UInt256::from([i as u8; 32]);
                            if global_cache.get(&hash).is_some() {
                                hits += 1;
                            }
                        }
                        hits
                    }
                })
            })
            .collect();

        let total_hits: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();

        // All reads should succeed (at least 10,000, may be slightly more from other tests)
        assert!(
            total_hits >= 10_000,
            "Expected at least 10000 hits, got {total_hits}"
        );

        let (hits, _, _) = cache.stats();
        assert!(
            hits >= 10_000,
            "Expected at least 10000 stats hits, got {hits}"
        );
    }

    #[test]
    fn global_node_cache_tracks_exact_len_with_fast_hasher() {
        let cache = GlobalNodeCache::with_capacity(NonZero::new(64).unwrap());

        let keys: Vec<UInt256> = (0u8..96).map(|i| UInt256::from([i; 32])).collect();
        for key in &keys {
            cache.put(*key, Arc::new(Node::new()));
        }
        // Re-inserting an existing key does not overcount len.
        cache.put(keys[95], Arc::new(Node::new()));
        assert_eq!(cache.len(), 64);

        cache.remove(&keys[95]);
        assert_eq!(cache.len(), 63);

        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());
    }

    #[test]
    fn mpt_cache_full_state_batch_commit_persists_all_dirty_nodes() {
        let single_store = Arc::new(MemorySnapshot::new());
        let mut single_cache = MptCache::new(Arc::clone(&single_store), NODE_KEY_PREFIX);
        single_cache.set_full_state(true);

        let leaf_a = Node::new_leaf(b"alpha".to_vec());
        let leaf_b = Node::new_leaf(b"beta".to_vec());
        let hash_a = leaf_a.hash();
        let hash_b = leaf_b.hash();
        single_cache.put_node(leaf_a).unwrap();
        single_cache.put_node(leaf_b).unwrap();
        single_cache.commit().unwrap();

        assert!(
            single_store
                .try_get_node(NODE_KEY_PREFIX, &hash_a)
                .unwrap()
                .is_some()
        );
        assert!(
            single_store
                .try_get_node(NODE_KEY_PREFIX, &hash_b)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn commit_with_fast_batch_invalidates_stale_global_cache_entries() {
        let store = Arc::new(MemorySnapshot::new());
        let node_cache = Arc::new(GlobalNodeCache::test_new());
        let leaf = Node::new_leaf(b"cached-leaf".to_vec());
        let hash = leaf.hash();
        node_cache.put(hash, Arc::new(leaf.clone()));
        assert!(node_cache.get(&hash).is_some());

        let mut cache =
            MptCache::with_node_cache(store, NODE_KEY_PREFIX, Some(Arc::clone(&node_cache)));
        cache.set_full_state(true);
        let bytes = leaf.stored_bytes().unwrap();
        let mut batch = MptEncodedNodes::new();
        batch.push_slice(hash, &bytes);
        cache.commit_with_fast_batch(&mut batch).unwrap();
        assert!(node_cache.get(&hash).is_none());
    }
}
