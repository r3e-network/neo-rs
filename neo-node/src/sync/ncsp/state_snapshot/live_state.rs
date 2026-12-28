//! Live contract state collection, root computation, and store writes.

use super::constants::{LEDGER_ID, STATE_BATCH, STATE_SERVICE_ID};
use anyhow::{Context, Result, bail};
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
    // Section 4 already uses the store's serialized keys (LE contract ID + suffix).
    // Keep the importer's exclusions on both write paths, before the first commit.
    for (key, _) in entries {
        let prefix = key
            .first_chunk::<4>()
            .context("NCSP v3 state entry key is shorter than 4 bytes")?;
        let id = i32::from_le_bytes(*prefix);
        if id == LEDGER_ID || id == STATE_SERVICE_ID {
            bail!("NCSP v3 state entry uses excluded contract id {id}");
        }
    }

    for chunk in entries.chunks(STATE_BATCH) {
        // Borrow the sorted rows intact, including empty values. Only None asks
        // for a snapshot fallback. A rejected commit must reach import rollback.
        if let Some(result) = store.commit_tracked_and_raw_entries(&mut [], chunk, None) {
            result.context("commit state batch")?;
            continue;
        }

        let mut cache = StoreCache::new_from_store(Arc::clone(store), false);
        for (key, value) in chunk {
            cache.try_update(StorageKey::from_bytes(key), StorageItem::from_slice(value))?;
        }
        cache.try_commit().context("commit state batch")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
