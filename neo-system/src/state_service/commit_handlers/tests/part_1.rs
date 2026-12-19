#![allow(dead_code, unused_imports)]

use super::super::trie_stores::{BlockTrieNodeStore, STATE_ROOT_NODE_CACHE_CAPACITY};
use super::super::*;
use super::*;
use crate::state_service::services::StateStoreService;
use neo_cryptography::mpt_trie::{ProofCache, ProofCacheNamespace};
use neo_protocol::execution::ApplicationExecuted;
use neo_protocol::payloads::{Block, Header};
use neo_storage::persistence::providers::memory_store::MemoryStore;
use neo_storage::persistence::store::Store;

#[test]
fn backed_block_snapshot_is_authoritative_for_mpt_absence() {
    let mpt_key = b"cold-node";
    let storage_key = TrieNodeStore::namespaced_key(mpt_key);
    let stored_value = vec![1, 2, 3];
    let mut persisted_cache = StoreCache::new(Arc::new(MemoryStore::new()));
    persisted_cache
        .try_add(
            storage_key.clone(),
            StorageItem::from_bytes(stored_value.clone()),
        )
        .unwrap();
    persisted_cache.try_commit().unwrap();
    let persisted = Arc::new(TrieNodeStore {
        store_cache: Arc::new(persisted_cache),
    });

    let empty_backing = StoreCache::new(Arc::new(MemoryStore::new()));
    let backed = BlockTrieNodeStore {
        persisted: persisted.as_ref(),
        snapshot: empty_backing.data_cache(),
    };
    assert_eq!(backed.try_get(mpt_key).unwrap(), None);

    let detached_snapshot = PersistenceDataCache::new(false);
    let detached = BlockTrieNodeStore {
        persisted: persisted.as_ref(),
        snapshot: &detached_snapshot,
    };
    assert_eq!(detached.try_get(mpt_key).unwrap(), Some(stored_value));
}

#[test]
fn test_commit_handlers_creation() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));

    let handlers = StateServiceCommitHandlers::new(cache, true);
    assert!(handlers.is_ok());
}

#[test]
fn test_commit_handlers_disabled() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, false).unwrap();

    // When disabled, commit_block should succeed but do nothing
    assert!(handlers.commit_block(0, &empty_snapshot()).is_ok());

    // Pending state root should remain None
    let state = handlers.trie_state.lock();
    assert!(state.pending_state_root.is_none());
}

#[test]
fn test_commit_block_computes_real_state_root() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"balance".to_vec())]);
    assert!(handlers.commit_block(100, &snapshot).is_ok());

    // Should have pending state root
    let state = handlers.trie_state.lock();
    assert!(state.pending_state_root.is_some());

    let state_root = state.pending_state_root.as_ref().unwrap();
    assert_eq!(state_root.index, 100);
    assert_eq!(
        state_root.version,
        super::super::super::state_root::CURRENT_VERSION
    );
    // The root is a real MPT hash over the storage changes: non-zero and
    // nothing is persisted before the committed handler runs.
    assert!(!state_root.root_hash.is_zero());
    drop(state);
    assert!(handlers.get_state_root(100).is_none());
}

#[test]
fn test_state_root_is_deterministic_across_nodes() {
    let changes: &[(i32, Vec<u8>, Vec<u8>)] = &[
        (2, b"alpha".to_vec(), b"one".to_vec()),
        (1, b"shared-prefix-a".to_vec(), b"three".to_vec()),
        (2, b"beta".to_vec(), b"two".to_vec()),
        (1, b"shared-prefix-b".to_vec(), b"four".to_vec()),
    ];
    let mut reversed = changes.to_vec();
    reversed.reverse();

    let handlers_a = StateServiceCommitHandlers::new(
        Arc::new(StoreCache::new(Arc::new(MemoryStore::new()))),
        true,
    )
    .unwrap();
    let handlers_b = StateServiceCommitHandlers::new(
        Arc::new(StoreCache::new(Arc::new(MemoryStore::new()))),
        true,
    )
    .unwrap();

    handlers_a
        .commit_block(4, &snapshot_with_changes(changes))
        .unwrap();
    handlers_b
        .commit_block(4, &snapshot_with_changes(&reversed))
        .unwrap();

    // Two independent nodes applying the same changes derive the same root.
    assert_eq!(pending_root(&handlers_a), pending_root(&handlers_b));
}

#[test]
fn ledger_contract_bookkeeping_is_excluded_from_state_root() {
    let contract_changes = &[(1, b"account".to_vec(), b"balance".to_vec())];
    let without_ledger = StateServiceCommitHandlers::new(
        Arc::new(StoreCache::new(Arc::new(MemoryStore::new()))),
        true,
    )
    .unwrap();
    let with_ledger = StateServiceCommitHandlers::new(
        Arc::new(StoreCache::new(Arc::new(MemoryStore::new()))),
        true,
    )
    .unwrap();
    without_ledger
        .commit_block(0, &snapshot_with_changes(contract_changes))
        .unwrap();

    let mut changes = contract_changes.to_vec();
    changes.push((-4, vec![0x0c], b"hash-and-index".to_vec()));
    changes.push((-4, vec![0x09, 0, 0, 0, 0], b"block-hash".to_vec()));
    with_ledger
        .commit_block(0, &snapshot_with_changes(&changes))
        .unwrap();

    assert_eq!(pending_root(&without_ledger), pending_root(&with_ledger));
}

#[test]
fn test_consecutive_blocks_produce_different_roots() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let snapshot_a = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    assert!(handlers.commit_block(1, &snapshot_a).is_ok());
    let root_a = pending_root(&handlers);
    finish_commit(&handlers, 1, &snapshot_a);

    let snapshot_b = snapshot_with_changes(&[(1, b"account".to_vec(), b"v2".to_vec())]);
    assert!(handlers.commit_block(2, &snapshot_b).is_ok());
    let root_b = pending_root(&handlers);
    finish_commit(&handlers, 2, &snapshot_b);

    assert_ne!(root_a, root_b);
    assert_eq!(handlers.current_root_hash(), Some(root_b));
    assert_eq!(handlers.get_state_root(1).unwrap().root_hash, root_a);
    assert_eq!(handlers.get_state_root(2).unwrap().root_hash, root_b);
}

#[test]
fn store_scoped_node_cache_matches_uncached_and_cold_restart_roots() {
    let cached_store = Arc::new(MemoryStore::new());
    let cached =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(cached_store.clone())), true)
            .unwrap();
    let uncached = StateServiceCommitHandlers::new(
        Arc::new(StoreCache::new(Arc::new(MemoryStore::new()))),
        true,
    )
    .unwrap();
    assert!(uncached.node_cache_stats().enabled);
    uncached.set_node_cache_enabled(false);
    assert!(!uncached.node_cache_stats().enabled);

    for (height, value) in [
        (1u32, b"one".as_slice()),
        (2, b"two".as_slice()),
        (3, b"three".as_slice()),
    ] {
        let changes = [
            (1, b"account".to_vec(), value.to_vec()),
            (2, b"other".to_vec(), value.to_vec()),
        ];
        let cached_snapshot = snapshot_with_changes(&changes);
        let uncached_snapshot = snapshot_with_changes(&changes);
        cached.commit_block(height, &cached_snapshot).unwrap();
        uncached.commit_block(height, &uncached_snapshot).unwrap();
        assert_eq!(pending_root(&cached), pending_root(&uncached));
        finish_commit(&cached, height, &cached_snapshot);
        finish_commit(&uncached, height, &uncached_snapshot);
    }

    let node_cache = cached.trie_state.lock().node_cache.clone().unwrap();
    // Warm blocks reuse the committed root directly and need not consult
    // this fallback cache. The recovered handler below must still be cold.
    assert!(node_cache.len() <= STATE_ROOT_NODE_CACHE_CAPACITY);
    let uncached_stats = uncached.node_cache_stats();
    assert_eq!((uncached_stats.hits, uncached_stats.misses), (0, 0));
    assert_eq!(uncached_stats.entries, 0);

    let mut persisted = cached_store.snapshot();
    let writer = Arc::get_mut(&mut persisted).expect("new memory-store snapshot");
    cached
        .store_cache
        .data_cache()
        .apply_tracked_to_writer(writer)
        .unwrap();
    writer.try_commit().unwrap();
    let recovered =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(cached_store)), true).unwrap();
    assert!(
        recovered
            .trie_state
            .lock()
            .node_cache
            .clone()
            .unwrap()
            .is_empty()
    );
    assert_eq!(recovered.recover_from_storage().unwrap(), Some(3));

    let changes = [(1, b"account".to_vec(), b"four".to_vec())];
    let cached_snapshot = snapshot_with_changes(&changes);
    let recovered_snapshot = snapshot_with_changes(&changes);
    cached.commit_block(4, &cached_snapshot).unwrap();
    recovered.commit_block(4, &recovered_snapshot).unwrap();
    assert_eq!(pending_root(&cached), pending_root(&recovered));
    let (_, misses, _) = recovered
        .trie_state
        .lock()
        .node_cache
        .clone()
        .unwrap()
        .stats();
    assert!(misses > 0, "a restart must begin with a cold cache");
}

#[test]
fn test_empty_block_without_prior_root_uses_canonical_empty_root_hash() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store.clone()));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    // C# `StateStore.UpdateLocalStateRootSnapshot`: an empty trie has canonical
    // `Trie.Root.Hash == Hash256([NodeType.Empty])`.
    let empty_hash = Trie::<TrieNodeStore>::empty_root_hash();
    let empty_snap = empty_snapshot();
    handlers
        .commit_block(1, &empty_snap)
        .expect("empty block should compute canonical empty root hash");
    assert_eq!(pending_root(&handlers), empty_hash);
    finish_commit(&handlers, 1, &empty_snap);
    stage_local_cursor(&handlers, 1);
    persist_to_store(&handlers, &store);

    // Recovery accepts the canonical empty root without requiring a stored trie node,
    // and subsequent writes cleanly extend the empty trie.
    let recovered =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(store)), true).unwrap();
    assert_eq!(recovered.recover_from_storage().unwrap(), Some(1));
    assert_eq!(recovered.current_root_hash(), Some(empty_hash));

    let next = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    recovered.commit_block(2, &next).unwrap();
    assert_ne!(pending_root(&recovered), empty_hash);
}

#[test]
fn test_empty_block_after_prior_root_keeps_previous_root() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    assert!(handlers.commit_block(1, &snapshot).is_ok());
    finish_commit(&handlers, 1, &snapshot);
    let root = handlers.current_root_hash().unwrap();

    // A block with no storage changes keeps the state (and root) unchanged.
    assert!(handlers.commit_block(2, &empty_snapshot()).is_ok());
    assert_eq!(pending_root(&handlers), root);
}

#[test]
fn test_deletions_change_the_state_root() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let key_x = StorageKey::new(3, b"key-x".to_vec());
    let key_y = StorageKey::new(3, b"key-y".to_vec());

    let snapshot_one = snapshot_with_changes(&[
        (3, b"key-x".to_vec(), b"v1".to_vec()),
        (3, b"key-y".to_vec(), b"v2".to_vec()),
    ]);
    handlers.commit_block(1, &snapshot_one).unwrap();
    finish_commit(&handlers, 1, &snapshot_one);
    let root_one = handlers.current_root_hash().unwrap();

    // Block two deletes key-x (tracked change with no value).
    let snapshot_two = PersistenceDataCache::new(false);
    snapshot_two
        .try_add(key_x.clone(), StorageItem::from_bytes(b"v1".to_vec()))
        .unwrap();
    snapshot_two
        .try_add(key_y.clone(), StorageItem::from_bytes(b"v2".to_vec()))
        .unwrap();
    // Establish the entries as the snapshot's committed baseline. Adding
    // and deleting in the same uncommitted change set cancels the entry,
    // whereas deleting this baseline records TrackState::Deleted.
    snapshot_two.commit();
    snapshot_two.try_delete(&key_x).unwrap();

    handlers.commit_block(2, &snapshot_two).unwrap();
    let root_two = pending_root(&handlers);
    assert_ne!(root_one, root_two);
    finish_commit(&handlers, 2, &snapshot_two);

    // The surviving key is still readable (and the deleted key is gone)
    // under the new root through the persisted node store.
    let mut trie =
        Trie::new_with_node_cache(handlers.node_store.clone(), Some(root_two), true, None);
    assert_eq!(trie.get(&key_y.to_array()).unwrap(), Some(b"v2".to_vec()));
    assert_eq!(trie.get(&key_x.to_array()).unwrap(), None);
}

#[test]
fn test_rollback_clears_pending() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    // Commit and verify pending state root exists
    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    assert!(handlers.commit_block(50, &snapshot).is_ok());
    assert!(handlers.trie_state.lock().pending_state_root.is_some());

    // Rollback should clear it
    assert!(handlers.rollback().is_ok());
    let state = handlers.trie_state.lock();
    assert!(state.pending_state_root.is_none());
    assert!(state.pending_root_node.is_none());
}

#[test]
fn warm_root_matches_cold_reload_and_rollback_preserves_committed_baseline() {
    let warm = StateServiceCommitHandlers::new(
        Arc::new(StoreCache::new(Arc::new(MemoryStore::new()))),
        true,
    )
    .unwrap();
    let cold = StateServiceCommitHandlers::new(
        Arc::new(StoreCache::new(Arc::new(MemoryStore::new()))),
        true,
    )
    .unwrap();

    let first = [(1, b"account".to_vec(), b"v1".to_vec())];
    let warm_snapshot = snapshot_with_changes(&first);
    let cold_snapshot = snapshot_with_changes(&first);
    warm.commit_block(1, &warm_snapshot).unwrap();
    cold.commit_block(1, &cold_snapshot).unwrap();
    assert_eq!(pending_root(&warm), pending_root(&cold));
    finish_commit(&warm, 1, &warm_snapshot);
    finish_commit(&cold, 1, &cold_snapshot);
    let committed_root = warm.current_root_hash();
    cold.trie_state.lock().current_root_node = None;

    // This candidate mutates the shared path but is never made durable.
    let aborted = [(1, b"account".to_vec(), b"aborted".to_vec())];
    let aborted_snapshot = snapshot_with_changes(&aborted);
    warm.commit_block(2, &aborted_snapshot).unwrap();
    warm.rollback().unwrap();
    assert_eq!(warm.current_root_hash(), committed_root);

    let second = [
        (1, b"account".to_vec(), b"v2".to_vec()),
        (2, b"other".to_vec(), b"v2".to_vec()),
    ];
    let warm_snapshot = snapshot_with_changes(&second);
    let cold_snapshot = snapshot_with_changes(&second);
    warm.commit_block(2, &warm_snapshot).unwrap();
    cold.commit_block(2, &cold_snapshot).unwrap();
    assert_eq!(pending_root(&warm), pending_root(&cold));
    finish_commit(&warm, 2, &warm_snapshot);
    finish_commit(&cold, 2, &cold_snapshot);
    cold.trie_state.lock().current_root_node = None;

    let third = [
        (1, b"account".to_vec(), b"v3".to_vec()),
        (2, b"other".to_vec(), b"v3".to_vec()),
    ];
    let warm_snapshot = snapshot_with_changes(&third);
    let cold_snapshot = snapshot_with_changes(&third);
    warm.commit_block(3, &warm_snapshot).unwrap();
    cold.commit_block(3, &cold_snapshot).unwrap();
    assert_eq!(pending_root(&warm), pending_root(&cold));
}

#[test]
fn test_persist_pending_state_root() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    assert!(handlers.commit_block(200, &snapshot).is_ok());
    let expected_root = pending_root(&handlers);

    handlers
        .store_cache
        .data_cache()
        .merge_tracked_items(&snapshot.tracked_items());
    snapshot.commit();

    // The committed callback consumes the pending root; the block snapshot
    // has already made the record visible through the parent cache.
    assert!(matches!(
        handlers.persist_pending_state_root(200),
        Ok(Some(ref persisted)) if persisted.root_hash == expected_root
    ));
    assert!(handlers.trie_state.lock().pending_state_root.is_none());
    assert_eq!(handlers.current_root_hash(), Some(expected_root));

    let record = handlers.get_state_root(200).expect("persisted record");
    assert_eq!(record.index, 200);
    assert_eq!(record.root_hash, expected_root);
    assert!(record.witness.is_none());
}

#[test]
fn test_persist_index_mismatch() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    assert!(handlers.commit_block(300, &snapshot).is_ok());

    // Try to finalize with the wrong index without committing the snapshot.
    assert!(handlers.persist_pending_state_root(301).unwrap().is_none());
    assert!(handlers.trie_state.lock().pending_state_root.is_none());
    assert!(handlers.get_state_root(300).is_none());
    assert!(handlers.get_state_root(301).is_none());
}

#[test]
fn test_state_root_supports_mpt_proofs() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let storage_key = StorageKey::new(7, b"proof-key".to_vec());
    let snapshot = snapshot_with_changes(&[(7, b"proof-key".to_vec(), b"proof-value".to_vec())]);
    assert!(handlers.commit_block(10, &snapshot).is_ok());
    let root = pending_root(&handlers);
    finish_commit(&handlers, 10, &snapshot);

    // Generate an inclusion proof from the persisted node store...
    let mut trie = Trie::new_with_node_cache(handlers.node_store.clone(), Some(root), true, None);
    let proof_set = trie
        .try_get_proof(&storage_key.to_array())
        .expect("generate proof")
        .expect("key present in trie");
    assert!(!proof_set.is_empty());

    // ...and validate it: the proof resolves the value under the root.
    assert_eq!(
        Trie::<TrieNodeStore>::verify_proof(root, &storage_key.to_array(), &proof_set)
            .expect("verify proof"),
        b"proof-value".to_vec()
    );

    // The same proof must not verify for a key that was never written.
    let missing = StorageKey::new(8, b"missing".to_vec());
    assert!(Trie::<TrieNodeStore>::verify_proof(root, &missing.to_array(), &proof_set).is_err());
}

#[test]
fn test_committed_root_proof_cache_survives_head_advance() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let storage_key = StorageKey::new(7, b"cached-proof-key".to_vec());
    let first_snapshot =
        snapshot_with_changes(&[(7, b"cached-proof-key".to_vec(), b"value-1".to_vec())]);
    assert!(handlers.commit_block(11, &first_snapshot).is_ok());
    let first_root = pending_root(&handlers);
    finish_commit(&handlers, 11, &first_snapshot);

    // A second block advances the head; the first root stays provable.
    let second_snapshot =
        snapshot_with_changes(&[(7, b"cached-proof-key".to_vec(), b"value-2".to_vec())]);
    assert!(handlers.commit_block(12, &second_snapshot).is_ok());
    let second_root = pending_root(&handlers);
    finish_commit(&handlers, 12, &second_snapshot);
    assert_ne!(first_root, second_root);
    assert_eq!(handlers.current_root_hash(), Some(second_root));

    // Proofs are cached per committed root, so history keeps working while
    // the current root moves on.
    let proof_cache = ProofCache::with_defaults();
    let namespace = ProofCacheNamespace::new(u64::from(STATE_ROOT_STORAGE_ID.unsigned_abs()));
    let mut trie =
        Trie::new_with_node_cache(handlers.node_store.clone(), Some(first_root), true, None);
    let committed = trie
        .committed_root()
        .expect("resolved root node is immutable");
    assert_eq!(committed.hash(), first_root);

    let key_bytes = storage_key.to_array();
    let first = trie
        .get_proof_cached(&proof_cache, committed, namespace, &key_bytes)
        .expect("cached proof")
        .expect("key present");
    let replay = trie
        .get_proof_cached(&proof_cache, committed, namespace, &key_bytes)
        .expect("cached proof replay")
        .expect("key present");
    assert!(Arc::ptr_eq(&first, &replay));
    assert_eq!(proof_cache.stats().hits, 1);
    assert_eq!(proof_cache.stats().constructions, 1);
    assert_eq!(
        Trie::<TrieNodeStore>::verify_proof(first_root, &key_bytes, &first.to_hash_set())
            .expect("verify cached proof"),
        b"value-1".to_vec()
    );

    // The cache is keyed by the committed root and does not follow the
    // head, so the entry stays valid after the head advanced.
    assert_eq!(handlers.current_root_hash(), Some(second_root));
    assert_eq!(proof_cache.len(), 1);
}
