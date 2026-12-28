//! Ordered Section 5 writes under the NCSP import sentinel.

use super::{
    Arc, Block, CompactPayload, CutoffManifest, HASH_KEY_SUFFIX, LEDGER_ID, LedgerContract,
    PREFIX_TRANSACTION, Result, STATE_SERVICE_ID, STUB_KEY_SUFFIX, StorageItem, StorageKey, Store,
    StoreCache, conflict_stub_bytes,
};
use anyhow::Context;
use neo_primitives::codec::{BinaryWriter, Serializable};
use neo_protocol::payloads::TransactionAttribute;
use neo_storage::persistence::data_cache::{DataCacheConfig, RawWriteArena};

fn new_batch(store: &dyn Store) -> Result<StoreCache> {
    // Only snapshot-backed caches can retain a packed arena until commit.
    // The read pin and tracked rows live for at most one batch.
    Ok(StoreCache::new_from_snapshot_with_config(
        store.try_snapshot()?,
        DataCacheConfig {
            enable_hot_key_cache: false,
            ..Default::default()
        },
    ))
}

fn commit_batch(mut cache: StoreCache, packed: RawWriteArena) -> Result<()> {
    cache.data_cache().stage_commit_only_raw_arena(packed)?;
    cache.try_commit()?;
    Ok(())
}

fn commit_records(store: &dyn Store, packed: &mut RawWriteArena) -> Result<()> {
    // Pure record batches need no MVCC reader. Reuse their allocation when
    // the backend accepts borrowed arenas. Never retry a failed commit.
    if let Some(result) = store.commit_raw_arena_and_deletes(packed, &[], None) {
        result?;
        packed.clear();
        Ok(())
    } else {
        commit_batch(new_batch(store)?, std::mem::take(packed))
    }
}

fn updates_script_cursor(block: &Block) -> bool {
    block.header.version() == 1 && !block.header.witness.verification_script().is_empty()
}

// Count writes, not just transactions. A conflict writes a hash stub plus one
// row per signer. Scanning the cache for its size per block would be quadratic.
fn anchor_rows(block: &Block) -> usize {
    let mut rows = 2 + block.transactions.len();
    if updates_script_cursor(block) {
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
    let store = store.as_ref();
    let mut packed = RawWriteArena::new();
    for batch in payload.historical.chunks(ROWS) {
        // Contract ID, transaction key suffix and the five-byte hash-only record.
        packed.reserve(batch.len(), batch.len() * (4 + HASH_KEY_SUFFIX + 5));
        for record in batch {
            let (key, item) =
                ledger.encode_transaction_hash_only_entry(&record.hash, record.height)?;
            key.with_serialized_bytes(|bytes| packed.push(bytes, item.value()));
        }
        commit_records(store, &mut packed).context("commit historical transaction hashes")?;
    }
    for batch in payload.stubs.chunks(ROWS) {
        packed.reserve(batch.len(), batch.len() * (4 + STUB_KEY_SUFFIX + 9));
        for stub in batch {
            let mut key = [0; 4 + STUB_KEY_SUFFIX];
            key[..4].copy_from_slice(&LEDGER_ID.to_le_bytes());
            let suffix = &mut key[4..];
            suffix[0] = PREFIX_TRANSACTION;
            suffix[1..HASH_KEY_SUFFIX].copy_from_slice(stub.hash.as_ref());
            suffix[HASH_KEY_SUFFIX..].copy_from_slice(stub.signer.as_ref());
            packed.push(&key, &conflict_stub_bytes(stub.height));
        }
        commit_records(store, &mut packed).context("commit conflict stubs")?;
    }

    // Keep a block indivisible even if it exceeds one of the soft budgets.
    // Flush before the next block so the cutoff is always in the final batch.
    let mut cache = new_batch(store)?;
    let mut writer = BinaryWriter::with_capacity(256);
    let (mut rows, mut bytes) = (0usize, 0usize);
    for (block, vm_states) in anchor_blocks {
        let block_rows = anchor_rows(block);
        let block_bytes = block.size();
        if rows != 0
            && (rows.saturating_add(block_rows) > ROWS
                || bytes.saturating_add(block_bytes) > WIRE_BYTES)
        {
            commit_batch(cache, std::mem::take(&mut packed)).context("commit anchor batch")?;
            cache = new_batch(store)?;
            (rows, bytes) = (0, 0);
        }
        // Preflight gives each anchor a unique height and hash. Only these two
        // rows are disjoint from tracked writes. Keep all cursor updates, VM
        // state checks and conflict overwrites in the ordinary ledger path.
        if block.transactions.is_empty() && vm_states.is_empty() && !updates_script_cursor(block) {
            let hash = block.hash();
            let (index_key, body_key) = ledger
                .encode_empty_block_raw_into(&block.header, &hash, &mut writer)
                .map_err(|e| anyhow::anyhow!("stage anchor block {}: {e}", block.index()))?;
            packed.push(&index_key, hash.as_ref());
            packed.push(&body_key, writer.as_bytes());
        } else {
            ledger
                .stage_anchor_block_with_vm_states(cache.data_cache(), block, vm_states)
                .map_err(|e| anyhow::anyhow!("stage anchor block {}: {e}", block.index()))?;
        }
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
    commit_batch(cache, packed).map_err(|e| anyhow::anyhow!("commit anchor ledger: {e}"))?;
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
    fn cutoff_packed_rows_match_typed_ledger_including_script_cursor() {
        let (payload, mut blocks, mut manifest) = fixture();
        for height in 4..=20 {
            let mut block = Block::new();
            block.header.set_index(height);
            block.header.set_prev_hash(blocks.last().unwrap().0.hash());
            if height >= 5 {
                block.header.set_version(1);
                let verification = if matches!(height, 5 | 15) {
                    vec![0x51]
                } else {
                    Vec::new()
                };
                block.header.witness = Witness::new_with_scripts(vec![0x40], verification);
            }
            blocks.push((block, Vec::new()));
        }
        manifest.cutoff_header = blocks.last().unwrap().0.header.clone();
        manifest.cutoff_height = manifest.cutoff_header.index();
        manifest.state_root.height = manifest.cutoff_height;

        // Independent reference using the ordinary typed writes for every row.
        let ledger = LedgerContract::new();
        let reference: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let mut typed = StoreCache::new(Arc::clone(&reference));
        for record in &payload.historical {
            let (key, item) = ledger
                .encode_transaction_hash_only_entry(&record.hash, record.height)
                .unwrap();
            typed.try_update(key, item).unwrap();
        }
        for stub in &payload.stubs {
            let key = StorageKey::create_with_uint256_uint160(
                LEDGER_ID,
                PREFIX_TRANSACTION,
                &stub.hash,
                &stub.signer,
            );
            typed
                .try_update(
                    key,
                    StorageItem::from_bytes(conflict_stub_bytes(stub.height)),
                )
                .unwrap();
        }
        for (block, states) in &blocks {
            ledger
                .stage_anchor_block_with_vm_states(typed.data_cache(), block, states)
                .unwrap();
        }
        ledger.stage_block_hash_index(typed.data_cache(), 1, &manifest.window_prev_hash);
        ledger
            .set_current_block_state(
                typed.data_cache(),
                &manifest.cutoff_header.hash(),
                manifest.cutoff_height,
            )
            .unwrap();
        typed.try_commit().unwrap();
        let ledger_rows = |store: &Arc<dyn Store>| {
            StoreCache::new_from_store(Arc::clone(store), true)
                .find(
                    Some(&StorageKey::new(LEDGER_ID, Vec::new())),
                    SeekDirection::Forward,
                )
                .map(|(key, item)| (key.to_array(), item.to_value()))
                .collect::<Vec<_>>()
        };
        let expected = ledger_rows(&reference);
        assert!(!expected.is_empty());
        for split in [false, true] {
            let actual: Arc<dyn Store> = Arc::new(MemoryStore::new());
            if split {
                write::<7, SECTION_FRAME_SOFT_BYTES>(&actual, &manifest, &payload, &blocks, &[])
                    .unwrap();
            } else {
                write::<STATE_BATCH, SECTION_FRAME_SOFT_BYTES>(
                    &actual,
                    &manifest,
                    &payload,
                    &blocks,
                    &[],
                )
                .unwrap();
            }
            assert_eq!(ledger_rows(&actual), expected);
            let cache = StoreCache::new_from_store(actual, true);
            assert_eq!(
                ledger
                    .get_last_header_with_script(&cache)
                    .unwrap()
                    .unwrap()
                    .index(),
                15
            );
        }
    }

    #[test]
    fn cutoff_empty_anchor_with_stray_vm_state_is_rejected_before_commit() {
        let (payload, mut blocks, manifest) = fixture();
        blocks[0].1.push(1);
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        mark_ncsp_import_in_progress(&store).unwrap();
        let err = write::<STATE_BATCH, SECTION_FRAME_SOFT_BYTES>(
            &store,
            &manifest,
            &payload,
            &blocks,
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("stage anchor block 0"), "{err}");
        assert!(has_incomplete_ncsp_import(&store));
        let cache = StoreCache::new_from_store(store, true);
        assert_eq!(
            LedgerContract::new()
                .get_block_hash_by_index(&cache, 0)
                .unwrap(),
            None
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
