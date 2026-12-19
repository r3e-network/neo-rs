#![allow(dead_code, unused_imports)]
use super::trie_stores::{BlockTrieNodeStore, STATE_ROOT_NODE_CACHE_CAPACITY};
use super::*;
use crate::state_service::services::StateStoreService;
use neo_cryptography::mpt_trie::{ProofCache, ProofCacheNamespace};
use neo_protocol::execution::ApplicationExecuted;
use neo_protocol::payloads::{Block, Header};
use neo_storage::persistence::providers::memory_store::MemoryStore;
use neo_storage::persistence::store::Store;

/// Builds a block snapshot carrying the given storage changes.
fn snapshot_with_changes(changes: &[(i32, Vec<u8>, Vec<u8>)]) -> PersistenceDataCache {
    let snapshot = PersistenceDataCache::new(false);
    for (id, key, value) in changes {
        snapshot
            .try_add(
                StorageKey::new(*id, key.clone()),
                StorageItem::from_bytes(value.clone()),
            )
            .expect("seed snapshot change");
    }
    snapshot
}

fn empty_snapshot() -> PersistenceDataCache {
    PersistenceDataCache::new(false)
}

fn pending_root(handlers: &StateServiceCommitHandlers) -> UInt256 {
    handlers
        .trie_state
        .lock()
        .pending_state_root
        .as_ref()
        .expect("pending state root")
        .root_hash
}

/// Mirrors PersistenceDataCache::clone_cache().commit(): the child changes become
/// visible in the parent StoreCache before the committed callback runs.
fn finish_commit(
    handlers: &StateServiceCommitHandlers,
    index: u32,
    snapshot: &PersistenceDataCache,
) {
    handlers
        .store_cache
        .data_cache()
        .merge_tracked_items(&snapshot.tracked_items());
    snapshot.commit();
    handlers.persist_pending_state_root(index).unwrap();
}

/// Makes the snapshot durable without consuming the pending root, mirroring
/// the real pipeline where the committed handler finishes the root.
fn commit_snapshot(handlers: &StateServiceCommitHandlers, snapshot: &PersistenceDataCache) {
    handlers
        .store_cache
        .data_cache()
        .merge_tracked_items(&snapshot.tracked_items());
    snapshot.commit();
}

/// Writes everything the handler staged into the backing store, mirroring a
/// real block commit.
fn persist_to_store(handlers: &StateServiceCommitHandlers, store: &Arc<dyn Store>) {
    let mut persisted = store.snapshot();
    let writer = Arc::get_mut(&mut persisted).expect("exclusive store snapshot");
    handlers
        .store_cache
        .data_cache()
        .apply_tracked_to_writer(writer)
        .expect("persist tracked state-service entries");
    writer.try_commit().expect("store commit");
}

/// Persists the local-commit cursor the way `StateRootStore` does.
fn stage_local_cursor(handlers: &StateServiceCommitHandlers, index: u32) {
    let key = StorageKey::new(STATE_ROOT_STORAGE_ID, vec![PREFIX_LOCAL_ROOT_INDEX]);
    let item = StorageItem::from_bytes(u64::from(index).to_be_bytes().to_vec());
    let result = if handlers.store_cache.get(&key).is_some() {
        handlers.store_cache.data_cache().try_update(key, item)
    } else {
        handlers.store_cache.data_cache().try_add(key, item)
    };
    result.expect("stage local root cursor");
}

/// Builds a record carrying a witness, i.e. a quorum-validated network root.
fn network_root_record(index: u32, root_hash: UInt256) -> StateRoot {
    let mut record = StateRoot::new_current(index, root_hash);
    record.witness = Some(neo_protocol::witness::Witness::new_with_scripts(
        vec![0x00],
        vec![0x51],
    ));
    record
}

/// Recording port for the post-persist broadcast contract.
struct RecordingContext {
    subscribers: bool,
    events: Mutex<Vec<PostPersistCommit>>,
}

impl RecordingContext {
    fn with_subscribers() -> Self {
        Self {
            subscribers: true,
            events: Mutex::new(Vec::new()),
        }
    }

    fn without_subscribers() -> Self {
        Self {
            subscribers: false,
            events: Mutex::new(Vec::new()),
        }
    }

    fn events(&self) -> Vec<PostPersistCommit> {
        self.events.lock().clone()
    }
}

impl StateCommitContext for RecordingContext {
    fn state_store(&self) -> Result<Option<Arc<dyn StateStoreService>>, StateServiceError> {
        Ok(None)
    }

    fn publish_validated_root_persisted(&self, _event: ValidatedRootPersisted) {}

    fn has_post_persist_subscribers(&self) -> bool {
        self.subscribers
    }

    fn publish_post_persist_commit(&self, event: PostPersistCommit) {
        self.events.lock().push(event);
    }
}

fn block_at(index: u32) -> Block {
    let mut block = Block::from_parts(Header::default(), vec![]);
    block.header.set_index(index);
    block
}

mod part_1;
mod part_2;
