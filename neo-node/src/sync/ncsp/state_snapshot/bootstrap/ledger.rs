//! Ordered Section 5 writes under the NCSP import sentinel.

use super::{
    Arc, Block, CompactPayload, CutoffManifest, HASH_KEY_SUFFIX, LEDGER_ID, LedgerContract,
    PREFIX_TRANSACTION, Result, STATE_SERVICE_ID, STUB_KEY_SUFFIX, StorageItem, StorageKey, Store,
    StoreCache, conflict_stub_bytes,
};
use anyhow::Context;
use neo_primitives::codec::Serializable;
use neo_protocol::payloads::TransactionAttribute;
use neo_storage::persistence::data_cache::DataCacheConfig;

// Count writes, not just transactions. A conflict writes a hash stub plus one
// row per signer. Scanning the cache for its size per block would be quadratic.
fn anchor_rows(block: &Block) -> usize {
    let mut rows = 2 + block.transactions.len();
    if block.header.version() == 1 && !block.header.witness.verification_script().is_empty() {
        rows += 1;
    }
    for tx in &block.transactions {
        let conflicts = tx
            .attributes()
            .iter()
            .filter(|attr| matches!(attr, TransactionAttribute::Conflicts(_)))
            .count();
        rows += conflicts * (1 + tx.signers().len());
    }
    rows
}

/// Commit in package order so later anchors can replace historical records
/// and conflict stubs. The durable import sentinel remains set on every error.
pub(super) fn write<const ROWS: usize, const WIRE_BYTES: usize>(
    store: &Arc<dyn Store>,
    manifest: &CutoffManifest,
    payload: &CompactPayload,
    anchor_blocks: &[(Block, Vec<u8>)],
    external_anchors: &[crate::sync::ncsp::external_roots::ExternalTipAnchor],
) -> Result<()> {
    let ledger = LedgerContract::new();
    // Give each commit its own write set. The hot read cache has no reuse
    // across these batches and would retain copies of freshly written rows.
    let new_batch = || {
        StoreCache::new_from_store_with_config(
            Arc::clone(store),
            false,
            DataCacheConfig {
                enable_hot_key_cache: false,
                ..Default::default()
            },
        )
    };
    for batch in payload.historical.chunks(ROWS) {
        let mut cache = new_batch();
        for record in batch {
            let (key, item) =
                ledger.encode_transaction_hash_only_entry(&record.hash, record.height)?;
            cache.try_update(key, item)?;
        }
        cache
            .try_commit()
            .context("commit historical transaction hashes")?;
    }
    for batch in payload.stubs.chunks(ROWS) {
        let mut cache = new_batch();
        for stub in batch {
            let mut suffix = [0; STUB_KEY_SUFFIX];
            suffix[0] = PREFIX_TRANSACTION;
            suffix[1..HASH_KEY_SUFFIX].copy_from_slice(stub.hash.as_ref());
            suffix[HASH_KEY_SUFFIX..].copy_from_slice(stub.signer.as_ref());
            cache.try_update(
                StorageKey::from_slice(LEDGER_ID, &suffix),
                StorageItem::from_bytes(conflict_stub_bytes(stub.height)),
            )?;
        }
        cache.try_commit().context("commit conflict stubs")?;
    }

    // Keep a block indivisible even if it exceeds one of the soft budgets.
    // Flush before the next block so the cutoff is always in the final batch.
    let mut cache = new_batch();
    let (mut rows, mut bytes) = (0usize, 0usize);
    for (block, vm_states) in anchor_blocks {
        let block_rows = anchor_rows(block);
        let block_bytes = block.size();
        if rows != 0
            && (rows.saturating_add(block_rows) > ROWS
                || bytes.saturating_add(block_bytes) > WIRE_BYTES)
        {
            cache.try_commit().context("commit anchor batch")?;
            cache = new_batch();
            (rows, bytes) = (0, 0);
        }
        ledger
            .stage_anchor_block_with_vm_states(cache.data_cache(), block, vm_states)
            .map_err(|e| anyhow::anyhow!("stage anchor block {}: {e}", block.index()))?;
        rows += block_rows;
        bytes += block_bytes;
    }

    // Publish the tip, verified root and traceable floor together.
    let snapshot = cache.data_cache();
    if manifest.anchor_window_start > 1 {
        ledger.stage_block_hash_index(
            snapshot,
            manifest.anchor_window_start - 1,
            &manifest.window_prev_hash,
        );
    }
    let tip_hash = manifest.cutoff_header.hash();
    ledger
        .set_current_block_state(snapshot, &tip_hash, manifest.cutoff_height)
        .map_err(|e| anyhow::anyhow!("write current block pointer: {e}"))?;
    let verified_witness = manifest.state_root.witness.clone().or_else(|| {
        external_anchors
            .iter()
            .find_map(|anchor| anchor.witness.clone())
    });
    if let Some(witness) = verified_witness {
        let mut validated = neo_system::state_service::StateRoot::new_current(
            manifest.cutoff_height,
            manifest.state_root.root_hash,
        );
        validated.witness = Some(witness);
        neo_system::state_service::commit_handlers::stage_validated_state_root_record(
            &cache, &validated,
        )
        .map_err(|e| anyhow::anyhow!("stage validated cutoff state root: {e}"))?;
    }
    let floor_key = StorageKey::create(
        STATE_SERVICE_ID,
        neo_execution::ledger::PREFIX_TRACEABLE_LEDGER_FLOOR,
    );
    snapshot.try_update(
        floor_key,
        StorageItem::from_bytes(manifest.anchor_window_start.to_be_bytes().to_vec()),
    )?;
    cache
        .try_commit()
        .map_err(|e| anyhow::anyhow!("commit anchor ledger: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::ncsp::format::EpochRootAnchor;
    use crate::sync::ncsp::state_snapshot::bootstrap::{
        has_incomplete_ncsp_import, mark_ncsp_import_in_progress,
    };
    use crate::sync::ncsp::state_snapshot::constants::{SECTION_FRAME_SOFT_BYTES, STATE_BATCH};
    use crate::sync::ncsp::window_codec::{ConflictStub, HistoricalHash};
    use neo_primitives::{UInt160, UInt256};
    use neo_protocol::payloads::{Conflicts, Signer, Transaction, Witness, WitnessScope};
    use neo_storage::persistence::{SeekDirection, providers::MemoryStore};
    use neo_system::state_service::commit_handlers::read_validated_state_root_record;

    fn fixture() -> (CompactPayload, Vec<(Block, Vec<u8>)>, CutoffManifest) {
        let account = UInt160::from([7; 20]);
        let mut payload = CompactPayload::new();
        for n in 1..=3 {
            payload.historical.push(HistoricalHash {
                hash: UInt256::from([n; 32]),
                height: 1,
            });
            payload.stubs.push(ConflictStub {
                hash: UInt256::from([n + 10; 32]),
                signer: account,
                height: 2,
            });
        }

        // The transaction in the second anchor replaces its hash-only
        // conflict stub in the first. A split must preserve this order.
        let mut later = Transaction::new();
        later.set_script(vec![0x40]);
        later.set_signers(vec![Signer::new(account, WitnessScope::NONE)]);
        later.set_witnesses(vec![Witness::empty()]);
        let mut earlier = later.clone();
        earlier.set_nonce(1);
        earlier.set_attributes(vec![TransactionAttribute::Conflicts(Conflicts::new(
            later.hash(),
        ))]);
        let genesis = Block::new();
        let mut first = Block::new();
        first.header.set_index(2);
        first.header.set_prev_hash(UInt256::from([42; 32]));
        first.transactions.push(earlier);
        let mut last = Block::new();
        last.header.set_index(3);
        last.header.set_prev_hash(first.hash());
        last.transactions.push(later);
        let manifest = CutoffManifest {
            genesis_hash: genesis.hash(),
            cutoff_height: 3,
            cutoff_header: last.header.clone(),
            state_root: EpochRootAnchor {
                height: 3,
                root_hash: UInt256::from([8; 32]),
                witness: Some(Witness::new_with_scripts(vec![1], vec![2])),
            },
            anchor_window_start: 2,
            window_prev_hash: *first.prev_hash(),
        };
        let blocks = vec![(genesis, vec![]), (first, vec![0]), (last, vec![1])];
        (payload, blocks, manifest)
    }

    #[test]
    fn cutoff_ledger_splits_keep_every_key_and_later_transaction() {
        let (payload, blocks, manifest) = fixture();
        let rows = |store: &Arc<dyn Store>| {
            StoreCache::new_from_store(Arc::clone(store), true)
                .find(None, SeekDirection::Forward)
                .map(|(key, value)| (key.to_array(), value.value_bytes().into_owned()))
                .collect::<Vec<_>>()
        };
        let normal: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let split: Arc<dyn Store> = Arc::new(MemoryStore::new());
        write::<STATE_BATCH, SECTION_FRAME_SOFT_BYTES>(&normal, &manifest, &payload, &blocks, &[])
            .unwrap();
        write::<2, 1>(&split, &manifest, &payload, &blocks, &[]).unwrap();
        assert_eq!(rows(&normal), rows(&split));
        let cache = StoreCache::new_from_store(split, true);
        let ledger = LedgerContract::new();
        assert_eq!(ledger.current_index(&cache).unwrap(), 3);
        let tx = &blocks[2].0.transactions[0];
        assert_eq!(
            ledger
                .get_transaction_confirmation(&cache, &tx.hash())
                .unwrap()
                .unwrap()
                .block_index,
            3
        );
        assert!(
            read_validated_state_root_record(&cache, 3)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn cutoff_anchor_failure_after_a_split_preserves_sentinel_without_publishing_tip() {
        let (payload, mut blocks, manifest) = fixture();
        blocks[2].1.clear();
        for limit_by_size in [false, true] {
            let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
            mark_ncsp_import_in_progress(&store).unwrap();
            let result = if limit_by_size {
                write::<STATE_BATCH, 1>(&store, &manifest, &payload, &blocks, &[])
            } else {
                write::<2, SECTION_FRAME_SOFT_BYTES>(&store, &manifest, &payload, &blocks, &[])
            };
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("stage anchor block 3")
            );
            assert!(has_incomplete_ncsp_import(&store));
            let cache = StoreCache::new_from_store(store, true);
            let ledger = LedgerContract::new();
            assert_eq!(
                ledger.get_block_hash_by_index(&cache, 2).unwrap(),
                Some(blocks[1].0.hash())
            );
            assert_eq!(ledger.get_block_hash_by_index(&cache, 1).unwrap(), None);
            assert!(
                cache
                    .get(
                        &ledger
                            .encode_current_block_entry(&blocks[2].0.hash(), 3)
                            .unwrap()
                            .0
                    )
                    .is_none()
            );
            assert!(
                read_validated_state_root_record(&cache, 3)
                    .unwrap()
                    .is_none()
            );
            assert!(
                cache
                    .get(&StorageKey::create(
                        STATE_SERVICE_ID,
                        neo_execution::ledger::PREFIX_TRACEABLE_LEDGER_FLOOR
                    ))
                    .is_none()
            );
        }
    }

    #[cfg(feature = "mdbx")]
    #[test]
    fn cutoff_ledger_propagates_rejected_commits() {
        use neo_storage::persistence::providers::mdbx::{MdbxConfig, MdbxStore};
        let dir = tempfile::tempdir().unwrap();
        let mut config = MdbxConfig::default();
        config.storage.path = dir.path().to_owned();
        let store: Arc<dyn Store> = Arc::new(MdbxStore::open(&config).unwrap());
        mark_ncsp_import_in_progress(&store).unwrap();
        drop(store);
        config.storage.read_only = true;
        let store: Arc<dyn Store> = Arc::new(MdbxStore::open(&config).unwrap());
        let (mut payload, blocks, manifest) = fixture();
        for expected in ["historical", "conflict", "commit anchor batch"] {
            let err = write::<2, 1>(&store, &manifest, &payload, &blocks, &[]).unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
            assert!(has_incomplete_ncsp_import(&store));
            if expected == "historical" {
                payload.historical.clear();
            } else {
                payload.stubs.clear();
            }
        }
        let err = write::<STATE_BATCH, SECTION_FRAME_SOFT_BYTES>(
            &store,
            &manifest,
            &payload,
            &blocks,
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("commit anchor ledger"), "{err}");
        assert!(has_incomplete_ncsp_import(&store));
    }
}
