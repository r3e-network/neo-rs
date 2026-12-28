//! Live contract state collection, root computation, and store writes.

use super::constants::{LEDGER_ID, STATE_BATCH, STATE_SERVICE_ID};
use anyhow::{Context, Result, bail};
use neo_primitives::UInt256;
use neo_storage::persistence::providers::MemoryStore;
use neo_storage::persistence::{StoreCache, store::Store};
use neo_storage::{StorageItem, StorageKey};
use std::sync::Arc;

pub(in crate::sync::ncsp) fn collect_state_entries(cache: &StoreCache) -> Vec<(Vec<u8>, Vec<u8>)> {
    // Use the StateService scan for serialized ordering and exclusions. MDBX
    // can then skip the ledger and trie tables entirely.
    let mut entries = cache.data_cache().scan_plain_contract_state();
    // A cache overlay may still contain short, non-contract metadata keys.
    entries.retain(|(key, _)| key.len() >= 4);
    entries
}

pub(in crate::sync::ncsp) fn compute_state_root(
    entries: &[(Vec<u8>, Vec<u8>)],
    tip: u32,
) -> Result<UInt256> {
    // Callers pass the sorted rows from collect_state_entries. Only the rebuilt
    // trie and its metadata need a scratch store, never a copy of the plain rows.
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let (root, _) = neo_system::state_service::snap_sync::rebuild_mpt_from_sorted_entries(
        &store, tip, false, entries,
    )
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
