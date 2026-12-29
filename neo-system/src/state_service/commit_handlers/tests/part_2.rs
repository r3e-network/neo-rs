#![allow(dead_code, unused_imports)]

use super::super::trie_stores::{BlockTrieNodeStore, STATE_ROOT_NODE_CACHE_CAPACITY};
use super::super::*;
use super::*;
use crate::state_service::services::StateStoreService;
use neo_execution::ledger::ApplicationExecuted;
use neo_mpt::{ProofCache, ProofCacheNamespace};
use neo_protocol::payloads::{Block, Header};
use neo_storage::persistence::providers::memory_store::MemoryStore;
use neo_storage::persistence::store::Store;

#[test]
fn test_recover_from_storage_seeds_baseline() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(store.clone())), true).unwrap();

    // Commit two real blocks: root records, trie nodes and the local cursor
    // are all persisted by the commit path.
    let mut committed_root = None;
    for (height, value) in [(3u32, b"three".as_slice()), (5, b"five".as_slice())] {
        let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), value.to_vec())]);
        handlers.commit_block(height, &snapshot).unwrap();
        committed_root = Some(pending_root(&handlers));
        finish_commit(&handlers, height, &snapshot);
    }
    stage_local_cursor(&handlers, 5);
    persist_to_store(&handlers, &store);
    let root = committed_root.expect("committed root");

    // A fresh handler over a fresh cache recovers the locally committed root.
    let cache = Arc::new(StoreCache::new(store));
    let recovered = StateServiceCommitHandlers::new(cache, true).unwrap();
    assert_eq!(recovered.current_root_hash(), None);
    assert_eq!(recovered.recover_from_storage().unwrap(), Some(5));
    assert_eq!(recovered.current_root_hash(), Some(root));
    assert_eq!(recovered.get_state_root(5).unwrap().root_hash, root);
    assert!(recovered.get_state_root(4).is_none());

    // The recovered baseline extends the hydrated trie, so the next block
    // derives the same root as the original handler would.
    let changes = [(1, b"account".to_vec(), b"six".to_vec())];
    handlers
        .commit_block(6, &snapshot_with_changes(&changes))
        .unwrap();
    recovered
        .commit_block(6, &snapshot_with_changes(&changes))
        .unwrap();
    assert_eq!(pending_root(&handlers), pending_root(&recovered));
}

/// Blocks committed through the real pipeline stay provable at every root,
/// both through the handler's cache and through a cache over the persisted store.
#[test]
fn committed_blocks_stay_provable_at_every_root() {
    use crate::state_service::proofs::{StateProofError, get_proof, get_state, verify_proof};
    use neo_execution::contract_management::ContractManagement;
    use neo_execution::{ContractState, NefFile, manifest::ContractManifest};
    use neo_primitives::UInt160;
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, OpCode};

    const TOKEN_ID: i32 = 7;
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(store.clone())), true).unwrap();

    let token_hash = UInt160::from_bytes(&[0x42; 20]).unwrap();
    let contract = ContractState::new(
        TOKEN_ID,
        token_hash,
        NefFile::new("neo-rs-test".to_string(), vec![OpCode::RET.byte()]),
        ContractManifest::new("proof-token".to_string()),
    );
    let contract_bytes = BinarySerializer::serialize_stack_value(
        &contract.to_stack_value(),
        &ExecutionEngineLimits::default(),
    )
    .unwrap();
    let mut balance_key = vec![20];
    balance_key.extend_from_slice(&UInt160::zero().as_bytes());

    // Block 1 deploys the contract and credits a balance; block 2 changes the balance.
    let genesis = snapshot_with_changes(&[
        (
            -1,
            ContractManagement::contract_storage_key(&token_hash),
            contract_bytes,
        ),
        (TOKEN_ID, balance_key.clone(), vec![0xd2, 0x04]),
    ]);
    handlers.commit_block(1, &genesis).unwrap();
    let first_root = pending_root(&handlers);
    finish_commit(&handlers, 1, &genesis);

    let update = snapshot_with_changes(&[(TOKEN_ID, balance_key.clone(), vec![0xe8, 0x07])]);
    handlers.commit_block(2, &update).unwrap();
    let second_root = pending_root(&handlers);
    finish_commit(&handlers, 2, &update);
    assert_ne!(first_root, second_root);
    persist_to_store(&handlers, &store);

    let persisted = StoreCache::new(store);
    for cache in [handlers.store_cache.as_ref(), &persisted] {
        let proof = get_proof(cache, first_root, &token_hash, &balance_key).unwrap();
        assert_eq!(verify_proof(first_root, &proof).unwrap(), vec![0xd2, 0x04]);
        let proof = get_proof(cache, second_root, &token_hash, &balance_key).unwrap();
        assert_eq!(verify_proof(second_root, &proof).unwrap(), vec![0xe8, 0x07]);
        assert_eq!(
            verify_proof(first_root, &proof),
            Err(StateProofError::InvalidProof),
            "a proof for the new root must not verify under the old one"
        );
        assert_eq!(
            get_state(cache, second_root, &token_hash, &balance_key).unwrap(),
            vec![0xe8, 0x07]
        );
        assert_eq!(
            get_proof(cache, UInt256::from([0x11; 32]), &token_hash, &balance_key),
            Err(StateProofError::UnknownStateRoot)
        );
    }
}

#[test]
fn recovery_never_adopts_a_network_root_above_the_local_cursor() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(store.clone())), true).unwrap();

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"local".to_vec())]);
    handlers.commit_block(7, &snapshot).unwrap();
    let local_root = pending_root(&handlers);
    finish_commit(&handlers, 7, &snapshot);
    stage_local_cursor(&handlers, 7);

    // A quorum-validated root was persisted for a height whose block does
    // not exist locally yet. It must not become the trie baseline.
    let network = network_root_record(42, UInt256::from([0xAB; 32]));
    handlers
        .store_cache
        .data_cache()
        .try_add(
            state_root_record_key(42),
            StorageItem::from_bytes(serialize_state_root_record(&network)),
        )
        .unwrap();
    persist_to_store(&handlers, &store);

    let recovered =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(store)), true).unwrap();
    assert_eq!(recovered.recover_from_storage().unwrap(), Some(7));
    assert_eq!(recovered.current_root_hash(), Some(local_root));
}

#[test]
fn recovery_without_a_cursor_ignores_network_only_records() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut writer = StoreCache::new(store.clone());
    let network = network_root_record(9, UInt256::from([0xCD; 32]));
    writer
        .data_cache()
        .try_add(
            state_root_record_key(9),
            StorageItem::from_bytes(serialize_state_root_record(&network)),
        )
        .unwrap();
    writer.commit();

    // No local cursor and no unsigned record: this node has no locally
    // committed state, so recovery must start from an empty trie.
    let handlers = StateServiceCommitHandlers::new(Arc::new(StoreCache::new(store)), true).unwrap();
    assert_eq!(handlers.recover_from_storage().unwrap(), None);
    assert_eq!(handlers.current_root_hash(), None);
}

#[test]
fn recovery_refuses_a_cursor_whose_trie_node_is_missing() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut writer = StoreCache::new(store.clone());
    let root = UInt256::from([0x5A; 32]);
    writer
        .data_cache()
        .try_add(
            state_root_record_key(11),
            StorageItem::from_bytes(serialize_state_root_record(&StateRoot::new_current(
                11, root,
            ))),
        )
        .unwrap();
    writer
        .data_cache()
        .try_add(
            StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_LOCAL_ROOT_INDEX]),
            StorageItem::from_bytes(11u64.to_be_bytes().to_vec()),
        )
        .unwrap();
    writer.commit();

    let handlers = StateServiceCommitHandlers::new(Arc::new(StoreCache::new(store)), true).unwrap();
    let error = handlers
        .recover_from_storage()
        .expect_err("a root without its trie must not be adopted");
    assert!(
        error.message.contains("missing from local storage"),
        "unexpected error: {}",
        error.message
    );
    assert_eq!(handlers.current_root_hash(), None);
}

#[test]
fn test_recover_from_storage_without_records() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    assert_eq!(handlers.recover_from_storage().unwrap(), None);
    assert_eq!(handlers.current_root_hash(), None);
}

#[test]
fn test_state_service_storage_keys_are_namespaced() {
    let key = state_root_record_key(42);
    assert_eq!(key.id, STATE_ROOT_STORAGE_ID);
    assert_eq!(key.key(), &[PREFIX_STATE_ROOT, 0, 0, 0, 42][..]);

    // The dedicated id cannot collide with native contracts (small
    // negative ids) or deployed contracts (positive ids).
    const {
        assert!(STATE_ROOT_STORAGE_ID < -100);
    }

    // Root-record and trie-node keys share the id but differ in prefix.
    let node_key = TrieNodeStore::namespaced_key(&[0u8; 33]);
    assert_eq!(node_key.id, STATE_ROOT_STORAGE_ID);
    assert_eq!(node_key.key()[0], PREFIX_TRIE_NODE);
    assert_ne!(node_key.key()[0], PREFIX_STATE_ROOT);
}

#[test]
fn test_state_root_record_serialization_round_trip() {
    let root_hash = UInt256::from([7u8; 32]);

    // Unsigned record.
    let state_root = StateRoot::new_current(12, root_hash);
    let bytes = serialize_state_root_record(&state_root);
    assert_eq!(bytes.len(), 32 + 1 + 1);
    let decoded = deserialize_state_root_record(12, &bytes).unwrap();
    assert_eq!(decoded.index, 12);
    assert_eq!(
        decoded.version,
        super::super::super::state_root::CURRENT_VERSION
    );
    assert_eq!(decoded.root_hash, root_hash);
    assert!(decoded.witness.is_none());

    // Signed record.
    let invocation = vec![0x01u8, 0x02, 0x03];
    let verification = vec![0x04u8, 0x05];
    let mut signed = StateRoot::new_current(13, root_hash);
    signed.witness = Some(neo_protocol::witness::Witness::new_with_scripts(
        invocation.clone(),
        verification.clone(),
    ));
    let bytes = serialize_state_root_record(&signed);
    let decoded = deserialize_state_root_record(13, &bytes).unwrap();
    let witness = decoded.witness.expect("witness round trip");
    assert_eq!(witness.invocation_script(), invocation);
    assert_eq!(witness.verification_script(), verification);

    // Malformed inputs are rejected (fail-closed).
    assert!(deserialize_state_root_record(1, &[]).is_none());
    assert!(deserialize_state_root_record(1, &bytes[..40]).is_none());
}

#[test]
fn test_committing_handler() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store.clone()));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    // Create minimal block
    let header = Header::default();
    let mut block = Block::from_parts(header, vec![]);
    block.header.set_index(42);

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    let app_executed: Vec<ApplicationExecuted> = vec![];

    // Call committing hook (no runtime context: direct-embedder fallback)
    handlers.blockchain_committing_handler(None, &block, &snapshot, &app_executed);

    // Should have computed state root
    let state = handlers.trie_state.lock();
    assert!(state.pending_state_root.is_some());
    assert_eq!(state.pending_state_root.as_ref().unwrap().index, 42);
}

#[test]
fn test_committed_handler_persists_and_announces() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));
    let captured: Arc<Mutex<Vec<ValidatedRootPersisted>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_capture = captured.clone();
    let handlers = StateServiceCommitHandlers::new(cache, true)
        .unwrap()
        .with_event_sink(Arc::new(move |event| {
            sink_capture.lock().push(event);
        }));

    // First compute state root
    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    assert!(handlers.commit_block(99, &snapshot).is_ok());
    let expected_root = pending_root(&handlers);

    // Create minimal block
    let header = Header::default();
    let mut block = Block::from_parts(header, vec![]);
    block.header.set_index(99);

    // Commit the child snapshot into its parent before the committed callback.
    handlers
        .store_cache
        .data_cache()
        .merge_tracked_items(&snapshot.tracked_items());
    snapshot.commit();

    handlers.blockchain_committed_handler(None, &block);

    // Should have persisted (cleared pending), stored the record and
    // announced the ValidatedRootPersisted event through the sink.
    assert!(handlers.trie_state.lock().pending_state_root.is_none());
    assert_eq!(handlers.current_root_hash(), Some(expected_root));
    assert_eq!(
        handlers.get_state_root(99).unwrap().root_hash,
        expected_root
    );

    let events = captured.lock();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].index, 99);
}

#[test]
fn test_run_during_fast_sync() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store));

    let enabled_handlers = StateServiceCommitHandlers::new(Arc::clone(&cache), true).unwrap();
    let disabled_handlers = StateServiceCommitHandlers::new(cache, false).unwrap();

    assert!(enabled_handlers.run_during_fast_sync());
    assert!(!disabled_handlers.run_during_fast_sync());
}

#[test]
fn test_try_committing_handler() {
    let store = Arc::new(MemoryStore::new());
    let cache = Arc::new(StoreCache::new(store.clone()));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let header = Header::default();
    let mut block = Block::from_parts(header, vec![]);
    block.header.set_index(77);

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"v1".to_vec())]);
    let app_executed: Vec<ApplicationExecuted> = vec![];

    // Call fallible version
    let result = handlers.try_blockchain_committing_handler(None, &block, &snapshot, &app_executed);

    assert!(result.is_ok());

    // Should have computed state root
    let state = handlers.trie_state.lock();
    assert!(state.pending_state_root.is_some());
    assert_eq!(state.pending_state_root.as_ref().unwrap().index, 77);
}

#[test]
fn committed_handler_broadcasts_block_root_and_changeset_to_subscribers() {
    let cache = Arc::new(StoreCache::new(Arc::new(MemoryStore::new())));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();
    let context = RecordingContext::with_subscribers();

    let block = block_at(4);
    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"balance".to_vec())]);
    handlers
        .commit_block(4, &snapshot)
        .expect("compute state root");
    let root = pending_root(&handlers);
    commit_snapshot(&handlers, &snapshot);

    handlers.blockchain_committed_handler(Some(&context), &block);

    let events = context.events();
    assert_eq!(events.len(), 1, "exactly one broadcast per committed block");
    let event = &events[0];
    assert_eq!(event.index, 4);
    assert_eq!(event.block_hash, block.hash());
    assert_eq!(event.block.hash(), block.hash());
    assert_eq!(event.block.index(), 4);
    assert_eq!(event.state_root, root);
    assert_eq!(event.changeset.len(), 1);
    assert_eq!(event.changeset[0].1.as_deref(), Some(b"balance".as_slice()));
    // Consumed: the changeset cannot leak into a later block's broadcast.
    assert!(handlers.pending_changes.lock().is_none());
    handlers.blockchain_committed_handler(Some(&context), &block);
    assert_eq!(context.events().len(), 1);
}

#[test]
fn committed_handler_skips_the_broadcast_without_subscribers() {
    let cache = Arc::new(StoreCache::new(Arc::new(MemoryStore::new())));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();
    let context = RecordingContext::without_subscribers();

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"balance".to_vec())]);
    handlers
        .commit_block(4, &snapshot)
        .expect("compute state root");
    commit_snapshot(&handlers, &snapshot);

    handlers.blockchain_committed_handler(Some(&context), &block_at(4));

    assert!(context.events().is_empty());
    // Even without a subscriber the staged changeset is consumed.
    assert!(handlers.pending_changes.lock().is_none());
}

#[test]
fn rollback_discards_the_staged_changeset() {
    let cache = Arc::new(StoreCache::new(Arc::new(MemoryStore::new())));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    let snapshot = snapshot_with_changes(&[(1, b"account".to_vec(), b"balance".to_vec())]);
    handlers
        .commit_block(2, &snapshot)
        .expect("compute state root");
    assert!(handlers.pending_changes.lock().is_some());

    handlers.rollback().expect("rollback");

    assert!(handlers.pending_changes.lock().is_none());
    assert!(handlers.trie_state.lock().pending_state_root.is_none());
}

#[test]
fn a_block_without_changes_broadcasts_an_empty_changeset() {
    let cache = Arc::new(StoreCache::new(Arc::new(MemoryStore::new())));
    let handlers = StateServiceCommitHandlers::new(cache, true).unwrap();

    // The first block establishes the trie baseline.
    let first = snapshot_with_changes(&[(1, b"account".to_vec(), b"balance".to_vec())]);
    handlers
        .commit_block(0, &first)
        .expect("compute state root");
    commit_snapshot(&handlers, &first);
    handlers.blockchain_committed_handler(None, &block_at(0));

    // The second block changes nothing: the root is kept and the broadcast
    // carries an empty changeset.
    let context = RecordingContext::with_subscribers();
    let empty = empty_snapshot();
    handlers
        .commit_block(1, &empty)
        .expect("empty block keeps the root");
    let root = pending_root(&handlers);
    commit_snapshot(&handlers, &empty);
    handlers.blockchain_committed_handler(Some(&context), &block_at(1));

    let events = context.events();
    assert_eq!(events.len(), 1);
    assert!(events[0].changeset.is_empty());
    assert_eq!(events[0].state_root, root);
}

#[test]
fn empty_change_fast_path_preserves_warm_root_and_batch_nodes_stay_provable() {
    use super::super::trie_stores::TrieNodeReader;

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(Arc::clone(&store))), true)
            .unwrap();

    // Block 0 with a change computes root and stages batch-updated trie nodes.
    let key = b"acct".to_vec();
    let first = snapshot_with_changes(&[(1, key.clone(), b"v1".to_vec())]);
    handlers.commit_block(0, &first).unwrap();
    let root0 = pending_root(&handlers);
    commit_snapshot(&handlers, &first);
    handlers.blockchain_committed_handler(None, &block_at(0));

    // Block 1 has zero storage changes and hits the empty-change fast path.
    let empty = empty_snapshot();
    handlers.commit_block(1, &empty).unwrap();
    let root1 = pending_root(&handlers);
    assert_eq!(root1, root0);
    commit_snapshot(&handlers, &empty);
    handlers.blockchain_committed_handler(None, &block_at(1));
    assert_eq!(handlers.current_root_hash(), Some(root0));

    persist_to_store(&handlers, &store);
    let persisted = StoreCache::new(store);
    let mut trie = Trie::new(Arc::new(TrieNodeReader::new(&persisted)), Some(root0), true);
    assert_eq!(
        trie.get(&StorageKey::new(1, key).to_array()).unwrap(),
        Some(b"v1".to_vec())
    );
}

#[test]
fn validated_horizon_retains_conflict_check_and_sequential_commits_reuse_scratch() {
    use super::super::trie_stores::TrieNodeReader;

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(Arc::clone(&store))), true)
            .unwrap();

    // Sequential commits with a live validated horizon advance the persisted root
    // horizon, reuse MptScratch, and keep resulting MPT nodes provable.
    let key0 = b"k0".to_vec();
    let s0 = snapshot_with_changes(&[(1, key0.clone(), b"v0".to_vec())]);
    handlers
        .commit_block_with_options_and_horizon(0, &s0, true, false, Some(None))
        .expect("block 0 commit");
    commit_snapshot(&handlers, &s0);
    handlers.blockchain_committed_handler(None, &block_at(0));

    let key1 = b"k1".to_vec();
    let s1 = snapshot_with_changes(&[
        (1, b"k2".to_vec(), b"v2".to_vec()),
        (1, b"k3".to_vec(), b"v3".to_vec()),
        (1, b"k4".to_vec(), b"v4".to_vec()),
        (1, key1.clone(), b"v1".to_vec()),
    ]);
    handlers
        .commit_block_with_options_and_horizon(1, &s1, false, false, Some(None))
        .expect("block 1 commit");
    let root1 = pending_root(&handlers);
    commit_snapshot(&handlers, &s1);
    handlers.blockchain_committed_handler(None, &block_at(1));

    {
        let trie_state = handlers.trie_state.lock();
        assert_eq!(trie_state.highest_persisted_root_index, Some(1));
        assert!(trie_state.root_horizon_initialized);
    }

    // An out-of-order quorum-validated root persisted ahead at height 5 forces
    // `commit_block_with_options_and_horizon` to probe storage and reject mismatches.
    let rogue = network_root_record(5, UInt256::from([0xEE; 32]));
    handlers
        .store_cache
        .data_cache()
        .try_add(
            state_root_record_key(5),
            StorageItem::from_bytes(serialize_state_root_record(&rogue)),
        )
        .unwrap();
    persist_to_store(&handlers, &store);

    let cache5 = StoreCache::new_from_store(Arc::clone(&store), false);
    let s5 = cache5.data_cache();
    s5.try_add(
        StorageKey::new(1, b"k5".to_vec()),
        StorageItem::from_bytes(b"v5".to_vec()),
    )
    .unwrap();
    let err = handlers
        .commit_block_with_options_and_horizon(5, s5, false, false, Some(Some(5)))
        .expect_err("out-of-order validated horizon must still detect conflicts");
    assert!(
        err.message.contains("state root conflict at index 5"),
        "unexpected error: {}",
        err.message
    );
    handlers.rollback().unwrap();

    persist_to_store(&handlers, &store);
    let persisted = StoreCache::new(store);
    let mut trie = Trie::new(Arc::new(TrieNodeReader::new(&persisted)), Some(root1), true);
    assert_eq!(
        trie.get(&StorageKey::new(1, key0).to_array()).unwrap(),
        Some(b"v0".to_vec())
    );
    assert_eq!(
        trie.get(&StorageKey::new(1, key1).to_array()).unwrap(),
        Some(b"v1".to_vec())
    );
}

#[test]
fn async_batch_submission_matches_sync_roots_and_drains_pending_journals() {
    use crate::state_service::async_pipeline::{AsyncStateRootConfig, PREFIX_PENDING_CHANGESET};
    use neo_storage::persistence::{ReadOnlyStoreGeneric, SeekDirection};

    let sync_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let async_store: Arc<dyn Store> = Arc::new(MemoryStore::new());

    let sync_handlers = StateServiceCommitHandlers::new_with_full_state(
        Arc::new(StoreCache::new(Arc::clone(&sync_store))),
        true,
        false,
    )
    .unwrap();
    let async_handlers = StateServiceCommitHandlers::new_with_full_state(
        Arc::new(StoreCache::new(Arc::clone(&async_store))),
        true,
        false,
    )
    .unwrap();
    assert!(async_handlers.node_cache_stats().enabled);

    async_handlers
        .enable_async_pipeline(
            Arc::clone(&async_store),
            None,
            AsyncStateRootConfig {
                full_state: false,
                queue_capacity: 64,
                max_batch_size: 8,
                fold_batch_roots: false,
                journal_changesets: true,
                ..Default::default()
            },
        )
        .expect("enable async pipeline");

    // Stage 16 blocks inside a single deferred async batch: Stage B must not
    // receive any work until `finish_async_batch(true)` runs post-commit.
    async_handlers.begin_async_batch();
    let mut expected_roots = Vec::new();
    for h in 0..16u32 {
        let changes = [(1, b"hot".to_vec(), h.to_le_bytes().to_vec())];
        let sync_snap = snapshot_with_changes(&changes);
        sync_handlers.commit_block(h, &sync_snap).unwrap();
        let root = pending_root(&sync_handlers);
        expected_roots.push(root);
        finish_commit(&sync_handlers, h, &sync_snap);

        let mut async_cache = StoreCache::new_from_store(Arc::clone(&async_store), false);
        let async_snap = async_cache.data_cache();
        for (cid, k, v) in &changes {
            let sk = StorageKey::new(*cid, k.clone());
            let item = StorageItem::from_bytes(v.clone());
            if async_snap.try_get_uncached(&sk).is_some() {
                async_snap.try_update(sk, item).unwrap();
            } else {
                async_snap.try_add(sk, item).unwrap();
            }
        }
        let blk = block_at(h);
        async_handlers
            .try_blockchain_committing_handler(None, &blk, async_snap, &[])
            .unwrap();
        async_cache.try_commit().unwrap();
        async_handlers.blockchain_committed_handler(None, &blk);
    }
    assert_eq!(
        async_handlers
            .async_pipeline_stats()
            .unwrap()
            .submitted_height,
        None,
        "deferred async batch must not submit work before Stage-A commit"
    );
    async_handlers.finish_async_batch(true).unwrap();

    for (h, expected) in expected_roots.iter().enumerate() {
        let got = async_handlers
            .wait_until_height(h as u32, std::time::Duration::from_secs(10))
            .unwrap()
            .expect("async root");
        assert_eq!(got, *expected, "state root mismatch at height {h}");
    }

    let journal_prefix =
        StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_PENDING_CHANGESET]).to_array();
    let leftover_journals = async_store
        .snapshot()
        .find(Some(&journal_prefix), SeekDirection::Forward)
        .count();
    assert_eq!(leftover_journals, 0, "all 0xf5 journals must be drained");
}

#[test]
fn test_pruned_missing_baseline_rebuilds_trie() {
    let ref_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let ref_handlers =
        StateServiceCommitHandlers::new(Arc::new(StoreCache::new(ref_store)), true).unwrap();
    let snap0 = snapshot_with_changes(&[(1, b"acct".to_vec(), b"seed".to_vec())]);
    ref_handlers.commit_block(0, &snap0).unwrap();
    finish_commit(&ref_handlers, 0, &snap0);
    let snap1 = snapshot_with_changes(&[(1, b"other".to_vec(), b"v1".to_vec())]);
    ref_handlers.commit_block(1, &snap1).unwrap();
    let expected_root = pending_root(&ref_handlers);

    // Backing store holds block-0 plain state but no local MPT root cursor.
    let pruned_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut seed = StoreCache::new_from_snapshot(pruned_store.snapshot());
    seed.try_add(
        StorageKey::new(1, b"acct".to_vec()),
        StorageItem::from_bytes(b"seed".to_vec()),
    )
    .unwrap();
    seed.try_commit().unwrap();

    let pruned = StateServiceCommitHandlers::new_with_full_state(
        Arc::new(StoreCache::new(Arc::clone(&pruned_store))),
        true,
        false,
    )
    .unwrap();
    let mut snap1_sc = StoreCache::new_from_snapshot(pruned_store.snapshot());
    snap1_sc
        .try_add(
            StorageKey::new(1, b"other".to_vec()),
            StorageItem::from_bytes(b"v1".to_vec()),
        )
        .unwrap();
    assert!(
        pruned
            .try_begin_batch_session(snap1_sc.data_cache(), None, 1)
            .is_none(),
        "pruned batch session must reject height > 0 without a baseline root"
    );
    pruned.commit_block(1, snap1_sc.data_cache()).unwrap();
    assert_eq!(pending_root(&pruned), expected_root);
}

#[test]
fn test_deferred_mpt_does_not_skip_when_validated_subscriber_attached() {
    struct ValidatedListener;
    impl crate::state_service::context::StateCommitContext for ValidatedListener {
        fn state_store(
            &self,
        ) -> Result<
            Option<Arc<dyn crate::state_service::services::StateStoreService>>,
            StateServiceError,
        > {
            Ok(None)
        }
        fn publish_validated_root_persisted(
            &self,
            _event: crate::state_service::ValidatedRootPersisted,
        ) {
        }
        fn has_validated_root_persisted_subscribers(&self) -> bool {
            true
        }
    }

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers = StateServiceCommitHandlers::new_with_full_state(
        Arc::new(StoreCache::new(store)),
        true,
        false,
    )
    .unwrap();
    handlers.set_catchup_defer_mpt(true);
    let snap = snapshot_with_changes(&[(1, b"k".to_vec(), b"v".to_vec())]);
    let block = Block::new();
    handlers
        .try_blockchain_committing_handler(Some(&ValidatedListener), &block, &snap, &[])
        .unwrap();
    assert!(
        !handlers.catchup_deferred_dirty.load(Ordering::Acquire),
        "validated subscriber must prevent deferred skip"
    );
}

#[test]
fn test_pruned_gap_batch_keeps_path_trie_consistent() {
    use neo_mpt::PathTrie;

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut seed = StoreCache::new_from_snapshot(store.snapshot());
    seed.try_add(
        StorageKey::new(1, b"acct".to_vec()),
        StorageItem::from_bytes(b"v0".to_vec()),
    )
    .unwrap();
    seed.try_commit().unwrap();

    // Simulate a pruned node resuming after a height gap with a multi-block batch.
    let handlers = StateServiceCommitHandlers::new_with_full_state(
        Arc::new(StoreCache::new(Arc::clone(&store))),
        true,
        false,
    )
    .unwrap();
    let mut batch = StoreCache::new_from_snapshot(store.snapshot());
    let root_h = batch.data_cache_arc();
    for (h, val) in [(1u32, b"v1".as_slice()), (2, b"v2"), (3, b"v3")] {
        let child = root_h.clone_cache_from_arc();
        child
            .try_update(
                StorageKey::new(1, b"acct".to_vec()),
                StorageItem::from_bytes(val.to_vec()),
            )
            .unwrap();
        handlers.commit_block(h, &child).unwrap();
        let root = pending_root(&handlers);
        child.commit();
        finish_commit(&handlers, h, &root_h);
        if h == 3 {
            batch.try_commit().unwrap();
            let trie_snap = super::super::trie_stores::TrieNodeStore {
                store_cache: Arc::new(StoreCache::new(Arc::clone(&store))),
            };
            PathTrie::open_verified(Arc::new(trie_snap), root)
                .expect("committed pruned PathTrie must verify at tip root");
        }
    }
}

#[test]
fn test_needs_sync_root_includes_validated_subscriber() {
    struct ValidatedOnly;
    impl crate::state_service::context::StateCommitContext for ValidatedOnly {
        fn state_store(
            &self,
        ) -> Result<
            Option<Arc<dyn crate::state_service::services::StateStoreService>>,
            StateServiceError,
        > {
            Ok(None)
        }
        fn publish_validated_root_persisted(
            &self,
            _event: crate::state_service::ValidatedRootPersisted,
        ) {
        }
        fn has_validated_root_persisted_subscribers(&self) -> bool {
            true
        }
    }

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers = StateServiceCommitHandlers::new(Arc::new(StoreCache::new(store)), true).unwrap();
    handlers.has_async_pipeline.store(true, Ordering::Release);
    assert!(handlers.needs_sync_root_on_commit(Some(&ValidatedOnly)));
    assert!(!handlers.needs_sync_root_on_commit(None));
}

#[test]
fn folded_span_reverse_uses_cumulative_value() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut backing = StoreCache::new(Arc::clone(&store));
    let key = StorageKey::new(1, vec![0xaa]);
    backing.add(key.clone(), StorageItem::from_bytes(b"s0".to_vec()));
    backing.commit();

    let cumulative = StoreCache::new(store).data_cache().clone();
    cumulative
        .try_update(key.clone(), StorageItem::from_bytes(b"s1".to_vec()))
        .unwrap();
    let changes = vec![(key.to_array(), Some(b"s2".to_vec()))];
    let reverse =
        super::super::handlers::capture_reverse_changes_from_current(&cumulative, &changes);
    assert_eq!(reverse.len(), 1);
    assert_eq!(reverse[0].1.as_deref(), Some(b"s1".as_slice()));
}

#[test]
fn batch_session_detaches_flat_history_on_folded_span() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers = StateServiceCommitHandlers::new_with_full_state(
        Arc::new(StoreCache::new(store.clone())),
        true,
        false,
    )
    .unwrap();
    let history = Arc::new(
        neo_storage::persistence::providers::static_file::FlatHistoryStore::open(
            dir.path(),
            neo_storage::persistence::providers::static_file::StaticFileConfig::default(),
            false,
        )
        .unwrap(),
    );
    let empty = Trie::<super::super::TrieNodeStore>::empty_root_hash();
    history
        .append_blocks_batch(
            &[
                neo_storage::persistence::providers::static_file::FlatHistoryRecord {
                    height: 0,
                    prev_root: UInt256::zero().to_array(),
                    new_root: empty.to_array(),
                    reverse_changes: Vec::new(),
                },
            ],
            true,
        )
        .unwrap();
    handlers.set_flat_history(Some(Arc::clone(&history)));
    // Seed genesis root at height 0 so height 1 is contiguous.
    {
        let mut cache = StoreCache::new(store.clone());
        let r0 = StateRoot::new_current(0, empty);
        cache
            .data_cache()
            .try_add(
                state_root_record_key(0),
                StorageItem::from_bytes(serialize_state_root_record(&r0)),
            )
            .unwrap();
        let cursor_key = StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_LOCAL_ROOT_INDEX]);
        cache
            .data_cache()
            .try_add(
                cursor_key,
                StorageItem::from_bytes(0u64.to_be_bytes().to_vec()),
            )
            .unwrap();
        cache.try_commit().unwrap();
    }
    assert_eq!(handlers.recover_from_storage().unwrap(), Some(0));

    let mut snap = StoreCache::new(store.clone());
    let k1 = StorageKey::new(1, vec![0x01]).to_array();
    let k4 = StorageKey::new(1, vec![0x04]).to_array();
    let k5 = StorageKey::new(1, vec![0x05]).to_array();
    let staged = {
        let mut session = handlers
            .try_begin_batch_session(snap.data_cache(), None, 1)
            .expect("session");
        assert!(
            session
                .advance_block_changes(1, &[(k1, Some(vec![1]))], true)
                .unwrap()
        );
        // Non-contiguous jump 1 -> 4 (simulating EmptySpan 2..=4).
        assert!(
            session
                .advance_block_changes(4, &[(k4, Some(vec![4]))], true)
                .unwrap()
        );
        assert!(
            session
                .advance_block_changes(5, &[(k5, Some(vec![5]))], true)
                .unwrap()
        );
        session.stage_and_detach().unwrap()
    };
    snap.try_commit().unwrap();
    staged.commit();

    assert!(
        handlers.flat_history().is_none(),
        "flat_history must detach"
    );
    assert_eq!(history.next_height(), 2, "block 1 history preserved");
}

#[test]
fn sync_single_block_folded_span_updates_undo_and_flat_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let handlers = StateServiceCommitHandlers::new_with_full_state(
        Arc::new(StoreCache::new(store.clone())),
        true,
        false,
    )
    .unwrap();
    let history = Arc::new(
        neo_storage::persistence::providers::static_file::FlatHistoryStore::open(
            dir.path(),
            neo_storage::persistence::providers::static_file::StaticFileConfig::default(),
            false,
        )
        .unwrap(),
    );
    handlers.set_flat_history(Some(Arc::clone(&history)));

    // Commit heights 0 and 1 normally.
    for (h, val) in [(0u32, b"v0".as_slice()), (1, b"v1")] {
        let mut sc = StoreCache::new_from_snapshot(store.snapshot());
        sc.data_cache()
            .try_add(
                StorageKey::new(1, vec![h as u8]),
                StorageItem::from_bytes(val.to_vec()),
            )
            .unwrap();
        handlers.commit_block(h, sc.data_cache()).unwrap();
        sc.try_commit().unwrap();
        finish_commit(&handlers, h, sc.data_cache());
    }
    assert_eq!(history.next_height(), 2);

    // Commit height 2 via sync 1-block folded span.
    let mut sc2 = StoreCache::new_from_snapshot(store.snapshot());
    sc2.data_cache()
        .try_add(
            StorageKey::new(1, vec![2]),
            StorageItem::from_bytes(b"v2".to_vec()),
        )
        .unwrap();
    handlers
        .stage_folded_span(2, 2, UInt256::from([2u8; 32]), sc2.data_cache(), None)
        .unwrap();
    sc2.try_commit().unwrap();
    handlers.finish_folded_span(true, None);
    assert!(handlers.flat_history().is_some());
    assert_eq!(history.next_height(), 3);
    assert_eq!(handlers.undo_ring.len(), 3);

    // Commit height 3 normally; FlatHistoryStore must remain contiguous and attached.
    let mut sc3 = StoreCache::new_from_snapshot(store.snapshot());
    sc3.data_cache()
        .try_add(
            StorageKey::new(1, vec![3]),
            StorageItem::from_bytes(b"v3".to_vec()),
        )
        .unwrap();
    handlers.commit_block(3, sc3.data_cache()).unwrap();
    sc3.try_commit().unwrap();
    finish_commit(&handlers, 3, sc3.data_cache());
    assert!(handlers.flat_history().is_some());
    assert_eq!(history.next_height(), 4);
    assert_eq!(handlers.undo_ring.len(), 4);
    let r1 = handlers.get_state_root(1).unwrap().root_hash;
    let r3 = handlers.get_state_root(3).unwrap().root_hash;
    assert!(handlers.undo_ring.rollback_ops_for_root(r3, r1).is_some());
}

#[test]
fn async_folded_span_and_fold_batch_detach_parent_flat_history() {
    use crate::state_service::async_pipeline::{AsyncBlockWork, AsyncStateRootConfig};
    use std::time::Duration;

    // Case A: fold_batch_roots = false + folded span detaches parent flat_history.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let handlers = StateServiceCommitHandlers::new_with_full_state(
            Arc::new(StoreCache::new(store.clone())),
            true,
            false,
        )
        .unwrap();
        let history = Arc::new(
            neo_storage::persistence::providers::static_file::FlatHistoryStore::open(
                dir.path(),
                neo_storage::persistence::providers::static_file::StaticFileConfig::default(),
                false,
            )
            .unwrap(),
        );
        handlers.set_flat_history(Some(history));
        handlers
            .enable_async_pipeline(
                store.clone(),
                None,
                AsyncStateRootConfig {
                    fold_batch_roots: false,
                    ..AsyncStateRootConfig::default()
                },
            )
            .unwrap();
        let p = handlers.async_pipeline.lock().clone().unwrap();
        p.submit_batch(vec![
            AsyncBlockWork {
                span_start_height: 0,
                height: 0,
                block_hash: UInt256::from([0u8; 32]),
                changeset: Vec::new(),
                reverse_changes: Some(Vec::new()),
                journaled: false,
            },
            AsyncBlockWork {
                span_start_height: 1,
                height: 3,
                block_hash: UInt256::from([3u8; 32]),
                changeset: Vec::new(),
                reverse_changes: None,
                journaled: false,
            },
        ])
        .unwrap();
        p.wait_until_height(3, Duration::from_secs(5)).unwrap();
        assert!(handlers.flat_history().is_none());
        assert!(handlers.history_context().2.is_none());
    }

    // Case B: fold_batch_roots = true + multi-block batch detaches before orphan 0xf6 on next block.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let handlers = StateServiceCommitHandlers::new_with_full_state(
            Arc::new(StoreCache::new(store.clone())),
            true,
            false,
        )
        .unwrap();
        let history = Arc::new(
            neo_storage::persistence::providers::static_file::FlatHistoryStore::open(
                dir.path(),
                neo_storage::persistence::providers::static_file::StaticFileConfig::default(),
                false,
            )
            .unwrap(),
        );
        handlers.set_flat_history(Some(history));
        handlers
            .enable_async_pipeline(
                store.clone(),
                None,
                AsyncStateRootConfig {
                    fold_batch_roots: true,
                    ..AsyncStateRootConfig::default()
                },
            )
            .unwrap();
        let p = handlers.async_pipeline.lock().clone().unwrap();
        p.submit_batch(vec![
            AsyncBlockWork {
                span_start_height: 0,
                height: 0,
                block_hash: UInt256::from([0u8; 32]),
                changeset: Vec::new(),
                reverse_changes: Some(Vec::new()),
                journaled: false,
            },
            AsyncBlockWork {
                span_start_height: 1,
                height: 1,
                block_hash: UInt256::from([1u8; 32]),
                changeset: vec![(StorageKey::new(1, vec![1]).to_array(), Some(vec![1]))],
                reverse_changes: Some(vec![(StorageKey::new(1, vec![1]).to_array(), None)]),
                journaled: false,
            },
        ])
        .unwrap();
        p.wait_until_height(1, Duration::from_secs(5)).unwrap();
        assert!(handlers.flat_history().is_none());
        assert!(handlers.history_context().2.is_none());
        assert!(!handlers.async_needs_reverse_changes());
    }
}

#[test]
fn missing_reverse_and_sync_gaps_detach_flat_history_without_orphan_index() {
    use crate::state_service::async_pipeline::{AsyncBlockWork, AsyncStateRootConfig};
    use crate::state_service::commit_handlers::PREFIX_ROOT_HEIGHT;
    use neo_storage::persistence::providers::static_file::{FlatHistoryStore, StaticFileConfig};

    let has_0xf6 = |store: &Arc<dyn Store>| -> bool {
        let prefix = StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_ROOT_HEIGHT]);
        store
            .find(Some(&prefix), SeekDirection::Forward)
            .next()
            .is_some()
    };

    // Case 1: async single-block work with reverse_changes: None detaches before staging 0xf6.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let handlers = StateServiceCommitHandlers::new_with_full_state(
            Arc::new(StoreCache::new(store.clone())),
            true,
            false,
        )
        .unwrap();
        let history = Arc::new(
            FlatHistoryStore::open(dir.path(), StaticFileConfig::default(), false).unwrap(),
        );
        handlers.set_flat_history(Some(history));
        handlers
            .enable_async_pipeline(store.clone(), None, AsyncStateRootConfig::default())
            .unwrap();
        let p = handlers.async_pipeline.lock().clone().unwrap();
        p.submit_batch(vec![AsyncBlockWork {
            span_start_height: 0,
            height: 0,
            block_hash: UInt256::from([0u8; 32]),
            changeset: Vec::new(),
            reverse_changes: None,
            journaled: true,
        }])
        .unwrap();
        p.wait_until_height(0, Duration::from_secs(5)).unwrap();
        assert!(handlers.flat_history().is_none());
        assert!(handlers.history_context().2.is_none());
        assert!(!has_0xf6(&store));
    }

    // Case 2: sync pruned_height_gap detaches flat_history and writes no orphan 0xf6.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let handlers = StateServiceCommitHandlers::new_with_full_state(
            Arc::new(StoreCache::new(store.clone())),
            true,
            false,
        )
        .unwrap();
        let history = Arc::new(
            FlatHistoryStore::open(dir.path(), StaticFileConfig::default(), false).unwrap(),
        );
        handlers.set_flat_history(Some(history));
        let mut cache = StoreCache::new_from_snapshot(store.snapshot());
        handlers
            .commit_block_with_options_and_horizon_root(
                5,
                cache.data_cache(),
                true,
                false,
                None,
                None,
            )
            .unwrap();
        cache.try_commit().unwrap();
        handlers
            .persist_pending_state_root_with_durability(5, true)
            .unwrap();
        assert!(handlers.flat_history().is_none());
        assert!(!has_0xf6(&store));
    }

    // Case 3: rebuild_deferred_mpt_at_tip detaches flat_history immediately.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let handlers = StateServiceCommitHandlers::new_with_full_state(
            Arc::new(StoreCache::new(store.clone())),
            true,
            false,
        )
        .unwrap();
        let history = Arc::new(
            FlatHistoryStore::open(dir.path(), StaticFileConfig::default(), false).unwrap(),
        );
        handlers.set_flat_history(Some(history));
        handlers
            .rebuild_deferred_mpt_at_tip(&store, None, 10)
            .unwrap();
        assert!(handlers.flat_history().is_none());
    }
}
