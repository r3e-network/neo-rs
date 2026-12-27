//! Cutoff state preflight validation, frame reading, and store bootstrap for `NCSP v3`.

use super::constants::*;
use super::ledger_records::conflict_stub_bytes;
use super::live_state::write_state_entries;
use super::window_payload::CompactPayload;
use crate::sync::ncsp::format::{
    CutoffManifest, EpochRootAnchor, MAX_FRAME_UNCOMPRESSED_BYTES, decompress_payload,
    sha256_prefix4,
};
use crate::sync::ncsp::verify::{
    verify_tip_header_witness_with_prev, verify_tip_state_root_witness_with_snapshot,
};
use anyhow::{Result, bail};
use neo_cryptography::MerkleTree;
use neo_execution::LedgerContract;
use neo_execution::ledger::validation::header::validate_header_against_previous_versioned;
use neo_execution::ledger::{validate_block_version, validate_primary_index};
use neo_primitives::UInt256;
use neo_protocol::payloads::{Block, Header, Witness};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::persistence::{
    PersistenceDataCache, StoreCache, store::Store, store_snapshot::clear_store_for_recovery,
};
use neo_storage::{StorageItem, StorageKey};
use neo_system::NeoSystem;
use neo_vm::VmState;
use std::io::Read;
use std::sync::Arc;

pub(in crate::sync::ncsp) fn anchor_window_start(
    tip: u32,
    max_traceable: u32,
    requested: Option<u32>,
) -> Result<u32> {
    let required = max_traceable.max(1);
    if let Some(window) = requested
        && window < required
    {
        bail!("NCSP v3 traceable window {window} is smaller than MaxTraceableBlocks {required}");
    }
    let window = requested.unwrap_or(required).max(required);
    Ok(tip.saturating_sub(window - 1).max(1))
}

pub(in crate::sync::ncsp) fn read_frame_after_tag(
    reader: &mut impl Read,
    tag: u8,
) -> Result<(u8, Vec<u8>)> {
    let mut kind = [0u8; 1];
    reader.read_exact(&mut kind)?;
    let mut lens = [0u8; 8];
    reader.read_exact(&mut lens)?;
    let uncomp = u32::from_le_bytes(lens[0..4].try_into().unwrap()) as usize;
    let comp = u32::from_le_bytes(lens[4..8].try_into().unwrap()) as usize;
    if uncomp > MAX_FRAME_UNCOMPRESSED_BYTES || comp > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("NCSP v3 frame exceeds size limit");
    }
    let mut digest = [0u8; 4];
    reader.read_exact(&mut digest)?;
    let mut compressed = vec![0u8; comp];
    reader.read_exact(&mut compressed)?;
    if sha256_prefix4(&compressed) != digest {
        bail!("NCSP v3 frame SHA-256 tag mismatch");
    }
    let _ = tag;
    let raw = decompress_payload(&compressed, uncomp)?;
    Ok((kind[0], raw))
}

fn verify_block_merkle(block: &Block) -> Result<()> {
    let tx_hashes = block
        .transactions
        .iter()
        .map(|tx| {
            tx.try_hash()
                .map_err(|e| anyhow::anyhow!("hash NCSP v3 transaction: {e}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let merkle = MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero);
    if block.header.merkle_root() != &merkle {
        bail!("NCSP v3 merkle root mismatch at height {}", block.index());
    }
    Ok(())
}

/// Apply the same unsigned header progression rules to both sections of a package.
pub(in crate::sync::ncsp) fn verify_next_block(
    block: &Block,
    previous: &Header,
    settings: &ProtocolSettings,
) -> Result<()> {
    validate_header_against_previous_versioned(
        &block.header,
        settings,
        previous.version(),
        previous.index(),
        &previous.hash(),
        previous.timestamp(),
    )
    .map_err(|reason| {
        anyhow::anyhow!(
            "NCSP v3 invalid header at height {}: {reason}",
            block.index()
        )
    })?;
    verify_block_merkle(block)
}

/// The compact ledger stores the raw TransactionState byte. Before Huyao
/// it was always NONE, even for transactions with a final execution receipt.
pub(in crate::sync::ncsp) fn verify_ledger_vm_states(
    settings: &ProtocolSettings,
    height: u32,
    states: &[u8],
) -> Result<()> {
    if !states.is_empty() {
        let huyao = settings.is_hardfork_enabled(Hardfork::HfHuyao, height);
        for &byte in states {
            let valid = if huyao {
                VmState::from_byte(byte).is_final()
            } else {
                byte == VmState::NONE.to_byte()
            };
            if !valid {
                bail!("NCSP v3 invalid transaction VM state {byte} at height {height}");
            }
        }
    }
    Ok(())
}

pub(in crate::sync::ncsp) fn verify_window(
    manifest: &CutoffManifest,
    blocks: &[(Block, Vec<u8>)],
    settings: &ProtocolSettings,
) -> Result<()> {
    let Some(((genesis, _), window)) = blocks.split_first() else {
        bail!("NCSP v3 package contains no genesis block");
    };
    if genesis.index() != 0 || genesis.hash() != manifest.genesis_hash {
        bail!("NCSP v3 genesis block does not match the manifest genesis hash");
    }
    verify_block_merkle(genesis)?;
    for (block, states) in blocks {
        if states.len() != block.transactions.len() {
            bail!(
                "NCSP v3 anchor block {} has {} transactions but {} VM states",
                block.index(),
                block.transactions.len(),
                states.len()
            );
        }
        verify_ledger_vm_states(settings, block.index(), states)?;
    }
    let Some((first, _)) = window.first() else {
        bail!("NCSP v3 anchor window is empty");
    };
    if first.index() != manifest.anchor_window_start {
        bail!(
            "NCSP v3 anchor window starts at {}, manifest says {}",
            first.index(),
            manifest.anchor_window_start
        );
    }
    let mut previous = &genesis.header;
    for (block, _) in window {
        if previous.index() == 0 && manifest.anchor_window_start > 1 {
            // Only the parent hash survives the gap before a clipped window.
            if block.prev_hash() != &manifest.window_prev_hash {
                bail!("NCSP v3 window parent mismatch at height {}", block.index());
            }
            validate_block_version(block.header.version())?;
            validate_primary_index(block.header.primary_index(), settings.validators_count)?;
            verify_block_merkle(block)?;
        } else {
            verify_next_block(block, previous, settings)?;
        }
        previous = &block.header;
    }
    if previous.index() != manifest.cutoff_height
        || previous.hash() != manifest.cutoff_header.hash()
    {
        bail!("NCSP v3 cutoff block does not match manifest cutoff_header");
    }
    Ok(())
}

fn ncsp_import_sentinel_key() -> StorageKey {
    StorageKey::create(STATE_SERVICE_ID, PREFIX_NCSP_IMPORT_IN_PROGRESS)
}

pub(crate) fn has_incomplete_ncsp_import(store: &Arc<dyn Store>) -> bool {
    store.try_get(&ncsp_import_sentinel_key()).is_some()
}

fn flush_store_durable_best_effort(store: &Arc<dyn Store>, context: &str) -> Result<()> {
    match store.try_flush_durable() {
        Ok(()) => Ok(()),
        Err(neo_storage::error::StorageError::InvalidOperation { .. }) => Ok(()),
        Err(e) => bail!("{context}: {e}"),
    }
}

pub(in crate::sync::ncsp) fn mark_ncsp_import_in_progress(store: &Arc<dyn Store>) -> Result<()> {
    let mut cache = StoreCache::new_from_store(Arc::clone(store), false);
    cache.update(
        ncsp_import_sentinel_key(),
        StorageItem::from_bytes(vec![1u8]),
    );
    cache
        .try_commit()
        .map_err(|e| anyhow::anyhow!("commit NCSP v3 in-progress sentinel: {e}"))?;
    flush_store_durable_best_effort(store, "durable flush NCSP v3 in-progress sentinel")
}

pub(in crate::sync::ncsp) fn clear_ncsp_import_in_progress(store: &Arc<dyn Store>) -> Result<()> {
    let mut cache = StoreCache::new_from_store(Arc::clone(store), false);
    cache.delete(ncsp_import_sentinel_key());
    cache
        .try_commit()
        .map_err(|e| anyhow::anyhow!("clear NCSP v3 in-progress sentinel: {e}"))?;
    flush_store_durable_best_effort(store, "durable flush NCSP v3 completion sentinel clear")
}

fn wipe_store_preserving_sentinel(store: &Arc<dyn Store>) -> Result<()> {
    clear_store_for_recovery(store.as_ref(), Some(&ncsp_import_sentinel_key().to_array()))
        .map_err(|e| anyhow::anyhow!("clear interrupted NCSP import: {e}"))
}

/// A retry may replace an interrupted tail with a shorter or different one.
/// Reset these stores while the durable import sentinel still blocks startup.
fn reset_import_indexes(system: &NeoSystem) -> Result<()> {
    if let Some(tracker) =
        system.get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()?
    {
        tracker
            .reset_store_after_rollback()
            .map_err(|e| anyhow::anyhow!("reset TokensTracker: {e}"))?;
    }
    if let Some(logs) =
        system.get_service::<neo_rpc_server::application_logs::ApplicationLogsService>()?
    {
        logs.reset_store_after_rollback()
            .map_err(|e| anyhow::anyhow!("reset ApplicationLogs: {e}"))?;
    }
    system
        .state_reads()
        .reset_all()
        .map_err(|e| anyhow::anyhow!("reset StateReads: {e}"))
}

/// Wipes any partially persisted or cryptographically rejected NCSP v3 state
/// from `system`'s store so the node cannot boot onto an unverified chain.
pub(in crate::sync::ncsp) fn rollback_incomplete_ncsp_import(system: &Arc<NeoSystem>) {
    if let Some(handlers) = system.state_commit_handlers()
        && handlers.is_async_pipeline_enabled()
    {
        let _ = handlers.shutdown_async_pipeline(PIPELINE_SHUTDOWN);
    }
    let store = system.store();
    if let Err(err) = wipe_store_preserving_sentinel(&store) {
        tracing::error!(
            target: "neo::ncsp",
            error = %err,
            "failed to wipe rejected NCSP v3 state; in-progress sentinel retained to block unsafe boot"
        );
        return;
    }
    if let Err(err) = reset_import_indexes(system) {
        tracing::error!(
            target: "neo::ncsp",
            error = %err,
            "failed to reset indexes after rejected NCSP v3 import; sentinel retained"
        );
        return;
    }
    if let Err(err) = clear_ncsp_import_in_progress(&store) {
        tracing::error!(
            target: "neo::ncsp",
            error = %err,
            "failed to clear NCSP v3 sentinel after rollback wipe"
        );
        return;
    }
    // Reset in-memory StateService & execution caches BEFORE re-persisting
    // genesis so `StateService` sees an empty store instead of the wiped tip.
    if let Some(handlers) = system.state_commit_handlers() {
        handlers.set_flat_history(None);
        let _ = handlers.recover_from_storage();
        handlers.undo_ring().clear();
    }
    system.clear_execution_caches_after_state_import();
    if let Err(err) = system.persist_genesis_if_absent() {
        tracing::error!(
            target: "neo::ncsp",
            error = %err,
            "failed to re-persist genesis block after NCSP v3 rollback wipe"
        );
    }
    let _ = system.reanchor_runtime_caches_to_store_tip();
}

/// Validates every cutoff manifest, record, `MaxTraceableBlocks`, `StateRoot`
/// witness, and `cutoff_header` BFT witness invariant in memory before touching
/// the live store.
fn preflight_validate_before_wipe(
    system: &Arc<NeoSystem>,
    settings: &ProtocolSettings,
    manifest: &CutoffManifest,
    state_entries: &[(Vec<u8>, Vec<u8>)],
    anchor_blocks: &[(Block, Vec<u8>)],
    payload: &CompactPayload,
    external_anchors: &[crate::sync::ncsp::external_roots::ExternalTipAnchor],
) -> Result<Witness> {
    let local_height = system.current_block_index();
    if local_height > 0 && !has_incomplete_ncsp_import(&system.store()) {
        bail!(
            "NCSP v3 import refuses to wipe a non-empty chain at height {local_height}; \
             use a fresh --storage directory or remove existing chain data first"
        );
    }

    let preflight_snapshot = PersistenceDataCache::new(false);
    for (key, value) in state_entries {
        if key.len() < 4 {
            bail!(
                "NCSP v3 state entry key is shorter than 4 bytes ({} bytes)",
                key.len()
            );
        }
        let storage_key = StorageKey::from_bytes(key);
        if storage_key.id == LEDGER_ID || storage_key.id == STATE_SERVICE_ID {
            bail!(
                "NCSP v3 state entry uses excluded contract id {}",
                storage_key.id
            );
        }
        if storage_key.id < 0 {
            preflight_snapshot.update(storage_key, StorageItem::from_bytes(value.clone()));
        }
    }

    for record in &payload.historical {
        if record.height == 0 || record.height >= manifest.anchor_window_start {
            bail!(
                "NCSP v3 historical hash {} is inside the retained window",
                record.hash
            );
        }
    }

    let ledger = LedgerContract::new();
    ledger
        .set_current_block_state(
            &preflight_snapshot,
            &manifest.cutoff_header.hash(),
            manifest.cutoff_height,
        )
        .map_err(|e| anyhow::anyhow!("seed preflight current block pointer: {e}"))?;

    let max_traceable = ledger
        .max_traceable_blocks_snapshot(&preflight_snapshot, settings)
        .map_err(|e| anyhow::anyhow!("read imported MaxTraceableBlocks: {e}"))?;
    let required_start = anchor_window_start(manifest.cutoff_height, max_traceable, None)?;
    if manifest.anchor_window_start > required_start {
        bail!(
            "NCSP v3 anchor window start {} is shorter than MaxTraceableBlocks {max_traceable} at height {}",
            manifest.anchor_window_start,
            manifest.cutoff_height
        );
    }

    let package_witness_verified = verify_tip_state_root_witness_with_snapshot(
        &preflight_snapshot,
        &manifest.state_root,
        settings,
    )?;
    let mut external_witness_verified = false;
    for anchor in external_anchors {
        if let Some(witness) = &anchor.witness {
            verify_tip_state_root_witness_with_snapshot(
                &preflight_snapshot,
                &EpochRootAnchor {
                    height: manifest.cutoff_height,
                    root_hash: anchor.root_hash,
                    witness: Some(witness.clone()),
                },
                settings,
            )?;
            external_witness_verified = true;
        }
    }
    if !cfg!(test) && !package_witness_verified && !external_witness_verified {
        bail!(
            "NCSP v3 import requires a verified committee StateRoot witness at height {}",
            manifest.cutoff_height
        );
    }

    let prev_next_consensus = anchor_blocks
        .iter()
        .rev()
        .nth(1)
        .filter(|(b, _)| b.index().checked_add(1) == Some(manifest.cutoff_height))
        .map(|(b, _)| *b.header.next_consensus());
    verify_tip_header_witness_with_prev(
        &preflight_snapshot,
        &manifest.cutoff_header,
        prev_next_consensus,
        settings,
    )
}

/// Section 5 drops witnesses. Keep the invocation on the cutoff and restore
/// its verified script at the v1 transition or first block of the signing epoch.
/// If history was clipped, stop at the earliest header with a known signer.
fn restore_cutoff_witness(blocks: &mut [(Block, Vec<u8>)], verified: Witness) {
    let Some(tip) = blocks.len().checked_sub(1) else {
        return;
    };
    let mut carrier = tip;
    while carrier >= 2 {
        let grandparent = &blocks[carrier - 2].0.header;
        let parent = &blocks[carrier - 1].0.header;
        if blocks[carrier].0.header.version() != 1
            || parent.version() != 1
            || grandparent.index().checked_add(1) != Some(parent.index())
            || grandparent.next_consensus() != parent.next_consensus()
        {
            break;
        }
        carrier -= 1;
    }
    let (invocation, script) = verified.into_scripts();
    blocks[tip]
        .0
        .header
        .witness
        .set_invocation_script(invocation);
    blocks[carrier]
        .0
        .header
        .witness
        .set_verification_script(script);
}

pub(in crate::sync::ncsp) fn apply_cutoff_import(
    system: &Arc<NeoSystem>,
    settings: &ProtocolSettings,
    manifest: &CutoffManifest,
    state_entries: &[(Vec<u8>, Vec<u8>)],
    anchor_blocks: &mut [(Block, Vec<u8>)],
    payload: &CompactPayload,
    external_anchors: &[crate::sync::ncsp::external_roots::ExternalTipAnchor],
) -> Result<()> {
    let verified_witness = preflight_validate_before_wipe(
        system,
        settings,
        manifest,
        state_entries,
        anchor_blocks,
        payload,
        external_anchors,
    )?;
    restore_cutoff_witness(anchor_blocks, verified_witness);

    if let Some(handlers) = system.state_commit_handlers()
        && handlers.is_async_pipeline_enabled()
    {
        handlers
            .shutdown_async_pipeline(PIPELINE_SHUTDOWN)
            .map_err(|e| anyhow::anyhow!("stop async state-root pipeline: {e}"))?;
    }

    let store = system.store();
    // Persist the crash-recovery sentinel before mutating the store; `import_ncsp_v3`
    // clears it only after Phase 4 cryptographic verification and durable flush succeed.
    let interrupted = has_incomplete_ncsp_import(&store);
    mark_ncsp_import_in_progress(&store)?;
    if interrupted {
        reset_import_indexes(system)?;
    }
    wipe_store_preserving_sentinel(&store)?;
    write_state_entries(&store, state_entries)?;

    let full_state = system
        .state_commit_handlers()
        .is_some_and(|handlers| handlers.is_full_state());
    let (rebuilt, _) = neo_system::state_service::snap_sync::rebuild_mpt_from_sorted_entries(
        &store,
        manifest.cutoff_height,
        full_state,
        state_entries,
    )
    .map_err(|e| anyhow::anyhow!("rebuild MPT from imported state: {e}"))?;
    if rebuilt.root_hash != manifest.state_root.root_hash {
        bail!(
            "NCSP v3 rebuilt cutoff state root {} does not match manifest root {}",
            rebuilt.root_hash,
            manifest.state_root.root_hash
        );
    }

    let ledger = LedgerContract::new();
    let mut cache = StoreCache::new_from_store(Arc::clone(&store), false);
    for record in &payload.historical {
        let (key, item) = ledger.encode_transaction_hash_only_entry(&record.hash, record.height)?;
        cache.update(key, item);
    }
    for stub in &payload.stubs {
        let mut suffix = Vec::with_capacity(STUB_KEY_SUFFIX);
        suffix.push(PREFIX_TRANSACTION);
        suffix.extend_from_slice(stub.hash.as_ref());
        suffix.extend_from_slice(stub.signer.as_ref());
        cache.update(
            StorageKey::from_slice(LEDGER_ID, &suffix),
            StorageItem::from_bytes(conflict_stub_bytes(stub.height)),
        );
    }
    cache
        .try_commit()
        .map_err(|e| anyhow::anyhow!("commit ledger records: {e}"))?;

    let snapshot = cache.data_cache_arc();
    for (block, vm_states) in anchor_blocks {
        ledger
            .stage_anchor_block_with_vm_states(snapshot.as_ref(), block, vm_states)
            .map_err(|e| anyhow::anyhow!("stage anchor block {}: {e}", block.index()))?;
    }
    if manifest.anchor_window_start > 1 {
        ledger.stage_block_hash_index(
            snapshot.as_ref(),
            manifest.anchor_window_start - 1,
            &manifest.window_prev_hash,
        );
    }
    let tip_hash = manifest.cutoff_header.hash();
    ledger
        .set_current_block_state(snapshot.as_ref(), &tip_hash, manifest.cutoff_height)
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
    snapshot.update(
        floor_key,
        StorageItem::from_bytes(manifest.anchor_window_start.to_be_bytes().to_vec()),
    );
    cache
        .try_commit()
        .map_err(|e| anyhow::anyhow!("commit anchor ledger: {e}"))?;

    if let Some(handlers) = system.state_commit_handlers() {
        // Jumping the chain tip to `manifest.cutoff_height` invalidates any contiguous
        // height-0 FlatHistoryStore cursor; detach it so subsequent blocks do not
        // permanently fail with non-contiguous flat-history height errors.
        handlers.set_flat_history(None);
        handlers.recover_from_storage().map_err(|e| {
            anyhow::anyhow!("recover state service after NCSP v3 cutoff import: {e}")
        })?;
        handlers.undo_ring().clear();
    }
    system.clear_execution_caches_after_state_import();
    system
        .reanchor_runtime_caches_to_store_tip()
        .map_err(|e| anyhow::anyhow!("reanchor runtime caches: {e}"))?;
    if let Ok(Some(tracker)) =
        system.get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()
    {
        let bootstrapped = tracker
            .bootstrap_native_balances_from_import(manifest.cutoff_height, |prefix| {
                let start = state_entries.partition_point(|(key, _)| key.as_slice() < prefix);
                let tail = &state_entries[start..];
                let len = tail.partition_point(|(key, _)| key.starts_with(prefix));
                &tail[..len]
            })
            .map_err(|e| anyhow::anyhow!("bootstrap TokensTracker native balances: {e}"))?;
        tracing::info!(
            target: "neo",
            cutoff_height = manifest.cutoff_height,
            native_balances = bootstrapped,
            "bootstrapped TokensTracker native NEO/GAS balances after NCSP v3 cutoff import"
        );
    }
    match store.try_flush_durable() {
        Ok(()) => {}
        Err(neo_storage::error::StorageError::InvalidOperation { .. }) => {}
        Err(e) => bail!("durable flush after NCSP v3 cutoff import: {e}"),
    }
    Ok(())
}
