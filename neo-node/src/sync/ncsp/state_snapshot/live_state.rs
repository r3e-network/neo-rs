//! Live contract state collection, root computation, and store writes.

use super::constants::{LEDGER_ID, STATE_BATCH, STATE_SERVICE_ID};
use anyhow::{Result, bail};
use neo_primitives::UInt256;
use neo_storage::persistence::providers::MemoryStore;
use neo_storage::persistence::{SeekDirection, StoreCache, store::Store};
use neo_storage::{StorageItem, StorageKey};
use std::sync::Arc;

pub(in crate::sync::ncsp) fn collect_state_entries(cache: &StoreCache) -> Vec<(Vec<u8>, Vec<u8>)> {
    // Pre-collect keys first to avoid reallocations during iteration
    let key_items: Vec<(Vec<u8>, Vec<u8>)> = cache
        .find(None, SeekDirection::Forward)
        .filter(|(key, _)| key.id != LEDGER_ID && key.id != STATE_SERVICE_ID)
        .map(|(key, item)| (key.to_array(), item.value_bytes().into_owned()))
        .collect();

    // In-place sort using the first element of the tuple as key
    // This avoids creating intermediate tuples and is cache-friendly
    let mut entries = key_items;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

pub(in crate::sync::ncsp) fn compute_state_root(
    entries: &[(Vec<u8>, Vec<u8>)],
    tip: u32,
) -> Result<UInt256> {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let mut cache = StoreCache::new_from_store(Arc::clone(&store), false);
    for (key, value) in entries {
        cache.update(
            StorageKey::from_bytes(key),
            StorageItem::from_bytes(value.clone()),
        );
    }
    cache
        .try_commit()
        .map_err(|e| anyhow::anyhow!("commit temporary state for root computation: {e}"))?;
    let (root, _) =
        neo_system::state_service::snap_sync::rebuild_mpt_from_plain_state(&store, tip, false)
            .map_err(|e| anyhow::anyhow!("compute state root from plain state: {e}"))?;
    Ok(root.root_hash)
}

pub(super) fn write_state_entries(
    store: &Arc<dyn Store>,
    entries: &[(Vec<u8>, Vec<u8>)],
) -> Result<()> {
    let chunk_size = STATE_BATCH;
    let total_chunks = entries.len().div_ceil(chunk_size);

    for chunk_idx in 0..total_chunks {
        let start = chunk_idx * chunk_size;
        let end = (start + chunk_size).min(entries.len());
        let chunk = &entries[start..end];

        let mut cache = StoreCache::new_from_store(Arc::clone(store), false);
        for (key, value) in chunk {
            let storage_key = StorageKey::from_bytes(key);
            if storage_key.id == LEDGER_ID || storage_key.id == STATE_SERVICE_ID {
                bail!(
                    "NCSP v3 state entry uses excluded contract id {}",
                    storage_key.id
                );
            }
            cache.update(storage_key, StorageItem::from_bytes(value.clone()));
        }
        cache
            .try_commit()
            .map_err(|e| anyhow::anyhow!("commit state batch: {e}"))?;
    }
    Ok(())
}
