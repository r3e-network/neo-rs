//! `NCSP v2` state-first importer.

use super::constants::*;
use super::ledger_records::conflict_stub_bytes;
use super::live_state::write_state_entries;
use super::record_codec::decode_kv_records;
use super::trusted_root::trusted_state_root_from_env;
use super::window_payload::CompactPayload;
use crate::sync::ncsp::format::{
    MAX_FRAME_UNCOMPRESSED_BYTES, NcspV2Manifest, TAG_EOF, TAG_SECTION4_STATE_FRAME,
    TAG_SECTION5_ANCHOR_FRAME, decompress_payload, read_v2_manifest, sha256_prefix4,
};
use crate::sync::ncsp::import::{
    ImportNcspSummary, verify_tip_header_witness_with_snapshot,
    verify_tip_state_root_witness_with_snapshot,
};
use anyhow::{Context, Result, bail};
use neo_cryptography::MerkleTree;
use neo_execution::LedgerContract;
use neo_primitives::UInt256;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, StoreCache, store::Store};
use neo_storage::{StorageItem, StorageKey};
use neo_system::NeoSystem;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

pub(in crate::sync::ncsp) fn verify_window(
    manifest: &NcspV2Manifest,
    blocks: &[(Block, Vec<u8>)],
) -> Result<()> {
    let Some((genesis, _)) = blocks.first() else {
        bail!("NCSP v2 package contains no genesis block");
    };
    if genesis.index() != 0 || genesis.hash() != manifest.genesis_hash {
        bail!("NCSP v2 genesis block does not match the manifest genesis hash");
    }
    let window: Vec<&(Block, Vec<u8>)> = blocks.iter().filter(|(b, _)| b.index() != 0).collect();
    if window.is_empty() {
        bail!("NCSP v2 anchor window is empty");
    }
    if window[0].0.index() != manifest.anchor_window_start {
        bail!(
            "NCSP v2 anchor window starts at {}, manifest says {}",
            window[0].0.index(),
            manifest.anchor_window_start
        );
    }
    let mut prev = if manifest.anchor_window_start <= 1 {
        manifest.genesis_hash
    } else {
        manifest.window_prev_hash
    }; // Verify chain from the appropriate parent
    for (block, _) in &window {
        if block.prev_hash() != &prev {
            bail!(
                "NCSP v2 hash chain broken at height {}: expected parent {prev}, found {}",
                block.index(),
                block.prev_hash()
            );
        }
        let tx_hashes: Vec<UInt256> = block
            .transactions
            .iter()
            .map(|tx| {
                tx.try_hash()
                    .map_err(|e| anyhow::anyhow!("hash window transaction: {e}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let merkle = if tx_hashes.is_empty() {
            UInt256::zero()
        } else {
            MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero)
        };
        if block.header.merkle_root() != &merkle {
            bail!("NCSP v2 merkle root mismatch at height {}", block.index());
        }
        prev = block.hash();
    }
    let tip = &window.last().unwrap().0;
    if tip.index() != manifest.tip_height || tip.header.hash() != manifest.tip_header.hash() {
        bail!("NCSP v2 tip block does not match manifest tip_header");
    }
    Ok(())
}

pub(super) fn finish_compact_import(
    system: &Arc<NeoSystem>,
    settings: &ProtocolSettings,
    manifest: &NcspV2Manifest,
    state_entries: &[(Vec<u8>, Vec<u8>)],
    payload: CompactPayload,
    started: Instant,
    external_anchors: &[crate::sync::ncsp::external_roots::ExternalTipAnchor],
) -> Result<ImportNcspSummary> {
    if payload.ledger_count() as u64 != manifest.total_ledger_records {
        bail!(
            "NCSP v2 ledger record count {} != manifest {}",
            payload.ledger_count(),
            manifest.total_ledger_records
        );
    }
    let (anchor_blocks, payload) = payload.assemble()?;
    verify_window(manifest, &anchor_blocks)?;
    apply_import(
        system,
        settings,
        manifest,
        state_entries,
        &anchor_blocks,
        &payload,
        external_anchors,
    )?;
    Ok(ImportNcspSummary {
        start_height: 0,
        final_height: manifest.tip_height,
        traceable_window_start: manifest.anchor_window_start,
        ancient_empty_spans: 0,
        ancient_empty_blocks_folded: 0,
        ancient_tx_blocks: 0,
        traceable_empty_blocks_folded: 0,
        traceable_tx_blocks: 0,
        epoch_roots_verified: 1,
        tip_witness_verified: manifest.tip_height == 0
            || !manifest.tip_header.witness.invocation_script().is_empty(),
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}

pub(super) fn wipe_store(store: &Arc<dyn Store>) -> Result<()> {
    let keys: Vec<StorageKey> = store
        .find(None, SeekDirection::Forward)
        .map(|(key, _)| key)
        .collect();

    // Pre-compute chunk boundaries for better memory predictability
    let chunk_size = STATE_BATCH;
    let total_chunks = keys.len().div_ceil(chunk_size);

    for chunk_idx in 0..total_chunks {
        let start = chunk_idx * chunk_size;
        let end = (start + chunk_size).min(keys.len());
        let chunk = &keys[start..end];

        let mut cache = StoreCache::new_from_store(Arc::clone(store), false);
        for key in chunk {
            cache.delete(key.clone());
        }
        cache
            .try_commit()
            .map_err(|e| anyhow::anyhow!("commit store wipe: {e}"))?;
    }
    Ok(())
}

/// Imports an `NCSP v2` package into `system`.
pub(crate) fn import_ncsp_v2(system: &Arc<NeoSystem>, path: &Path) -> Result<ImportNcspSummary> {
    let started = Instant::now();
    let local_height = system.current_block_index();
    if local_height > 0 {
        bail!(
            "NCSP v2 import refuses to wipe a non-empty chain at height {local_height}; \
             use a fresh --storage directory or remove existing chain data first"
        );
    }
    let mut pqc_sig_verified = false;
    let pinned_pk = if cfg!(test) {
        crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()?
    } else {
        Some(crate::sync::ncsp::published_trust::import_verifying_pubkey()?)
    };
    if let Some(pinned_pk) = pinned_pk {
        let mut sig_path = path.as_os_str().to_os_string();
        sig_path.push(".sig");
        crate::sync::ncsp::detached_signature::verify_ncsp_file_pqc_signature(
            path,
            Path::new(&sig_path),
            &pinned_pk,
        )?;
        pqc_sig_verified = true;
    }

    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = BufReader::with_capacity(8 * 1024 * 1024, file);
    let (_hdr, manifest) = read_v2_manifest(&mut reader)?;
    let settings = system.settings().clone();
    if manifest.network_magic != settings.network {
        bail!(
            "NCSP v2 network magic mismatch: package {}, node {}",
            manifest.network_magic,
            settings.network
        );
    }
    if manifest.genesis_hash != system.genesis_block().hash() {
        bail!("NCSP v2 genesis hash does not match the local genesis block");
    }

    let trusted = trusted_state_root_from_env()?;
    if let Some((height, hash)) = trusted {
        if height != manifest.tip_height {
            bail!(
                "trusted state root height {height} does not match package tip {}",
                manifest.tip_height
            );
        }
        if hash != manifest.state_root.root_hash {
            bail!("trusted state root does not match the package state root");
        }
    }
    if !cfg!(test) && !pqc_sig_verified {
        bail!("NCSP v2 import requires a verified ML-DSA-65 package signature");
    }

    let external_anchors =
        crate::sync::ncsp::external_roots::fetch_external_tip_anchors(manifest.tip_height)?;
    crate::sync::ncsp::external_roots::require_matching_external_tip(
        &external_anchors,
        manifest.tip_height,
        manifest.state_root.root_hash,
        manifest.tip_header.hash(),
    )?;

    let mut state_entries = Vec::new();
    let mut prev_key: Option<Vec<u8>> = None;
    loop {
        let mut tag = [0u8; 1];
        reader.read_exact(&mut tag)?;
        if tag[0] == TAG_EOF {
            bail!("NCSP v2 package ended before the state section");
        }
        if tag[0] == TAG_SECTION5_ANCHOR_FRAME {
            let (kind, raw) = read_frame_after_tag(&mut reader, tag[0])?;
            if !matches!(
                kind,
                ANCHOR_KIND_BLOCKS | ANCHOR_KIND_WINDOW_TX | ANCHOR_KIND_HISTORY | ANCHOR_KIND_STUB
            ) {
                bail!("unexpected NCSP v2 section 5 kind {kind}");
            }
            // We consumed the first section-5 frame while still expecting state frames.
            // Handle below by stashing.
            return finish_import_after_first_anchor(
                system,
                &settings,
                &manifest,
                state_entries,
                reader,
                kind,
                raw,
                started,
                &external_anchors,
            );
        }
        if tag[0] != TAG_SECTION4_STATE_FRAME {
            bail!("NCSP v2 unexpected tag {:#04x} in state section", tag[0]);
        }
        let (_kind, raw) = read_frame_after_tag(&mut reader, tag[0])?;
        let decoded = decode_kv_records(&raw, prev_key.as_deref())?;
        if let Some(last) = decoded.last() {
            prev_key = Some(last.0.clone());
        }
        state_entries.extend(decoded);
        if state_entries.len() as u64 > manifest.total_state_entries {
            bail!("NCSP v2 state section has more entries than the manifest");
        }
        if state_entries.len() as u64 == manifest.total_state_entries {
            break;
        }
    }
    if state_entries.len() as u64 != manifest.total_state_entries {
        bail!(
            "NCSP v2 state entry count {} != manifest {}",
            state_entries.len(),
            manifest.total_state_entries
        );
    }

    let mut payload = CompactPayload::new();
    loop {
        let mut tag = [0u8; 1];
        reader.read_exact(&mut tag)?;
        if tag[0] == TAG_EOF {
            reject_trailing_bytes(&mut reader)?;
            break;
        }
        if tag[0] != TAG_SECTION5_ANCHOR_FRAME {
            bail!("NCSP v2 unexpected tag {:#04x} in anchor section", tag[0]);
        }
        let (kind, raw) = read_frame_after_tag(&mut reader, tag[0])?;
        payload.ingest(&manifest, kind, &raw)?;
    }
    finish_compact_import(
        system,
        &settings,
        &manifest,
        &state_entries,
        payload,
        started,
        &external_anchors,
    )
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
        bail!("NCSP v2 frame exceeds size limit");
    }
    let mut digest = [0u8; 4];
    reader.read_exact(&mut digest)?;
    let mut compressed = vec![0u8; comp];
    reader.read_exact(&mut compressed)?;
    if sha256_prefix4(&compressed) != digest {
        bail!("NCSP v2 frame SHA-256 tag mismatch");
    }
    let _ = tag;
    let raw = decompress_payload(&compressed, uncomp)?;
    Ok((kind[0], raw))
}

fn reject_trailing_bytes(reader: &mut impl Read) -> Result<()> {
    let mut extra = [0u8; 1];
    match reader.read(&mut extra) {
        Ok(0) => Ok(()),
        Ok(_) => bail!("NCSP v2 package has trailing bytes after TAG_EOF"),
        Err(error) => Err(error).context("read NCSP v2 trailing bytes"),
    }
}

pub(super) fn finish_import_after_first_anchor(
    system: &Arc<NeoSystem>,
    settings: &ProtocolSettings,
    manifest: &NcspV2Manifest,
    state_entries: Vec<(Vec<u8>, Vec<u8>)>,
    mut reader: BufReader<File>,
    first_kind: u8,
    first_raw: Vec<u8>,
    started: Instant,
    external_anchors: &[crate::sync::ncsp::external_roots::ExternalTipAnchor],
) -> Result<ImportNcspSummary> {
    if state_entries.len() as u64 != manifest.total_state_entries {
        bail!(
            "NCSP v2 state entry count {} != manifest {}",
            state_entries.len(),
            manifest.total_state_entries
        );
    }
    let mut payload = CompactPayload::new();
    payload.ingest(manifest, first_kind, &first_raw)?;
    loop {
        let mut tag = [0u8; 1];
        reader.read_exact(&mut tag)?;
        if tag[0] == TAG_EOF {
            reject_trailing_bytes(&mut reader)?;
            break;
        }
        if tag[0] != TAG_SECTION5_ANCHOR_FRAME {
            bail!("NCSP v2 unexpected tag {:#04x} in anchor section", tag[0]);
        }
        let (kind, raw) = read_frame_after_tag(&mut reader, tag[0])?;
        payload.ingest(manifest, kind, &raw)?;
    }
    finish_compact_import(
        system,
        settings,
        manifest,
        &state_entries,
        payload,
        started,
        external_anchors,
    )
}

/// Validates every manifest, record, `MaxTraceableBlocks`, `StateRoot` witness,
/// and `tip_header` BFT witness invariant in memory before touching the live store.
fn preflight_validate_before_wipe(
    system: &Arc<NeoSystem>,
    settings: &ProtocolSettings,
    manifest: &NcspV2Manifest,
    state_entries: &[(Vec<u8>, Vec<u8>)],
    anchor_blocks: &[(Block, Vec<u8>)],
    payload: &CompactPayload,
    external_anchors: &[crate::sync::ncsp::external_roots::ExternalTipAnchor],
) -> Result<()> {
    let local_height = system.current_block_index();
    if local_height > 0 {
        bail!(
            "NCSP v2 import refuses to wipe a non-empty chain at height {local_height}; \
             use a fresh --storage directory or remove existing chain data first"
        );
    }

    let preflight_snapshot = PersistenceDataCache::new(false);
    for (key, value) in state_entries {
        if key.len() < 4 {
            bail!(
                "NCSP v2 state entry key is shorter than 4 bytes ({} bytes)",
                key.len()
            );
        }
        let storage_key = StorageKey::from_bytes(key);
        if storage_key.id == LEDGER_ID || storage_key.id == STATE_SERVICE_ID {
            bail!(
                "NCSP v2 state entry uses excluded contract id {}",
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
                "NCSP v2 historical hash {} is inside the retained window",
                record.hash
            );
        }
    }

    for (block, vm_states) in anchor_blocks {
        if vm_states.len() != block.transactions.len() {
            bail!(
                "NCSP v2 anchor block {} has {} transactions but {} VM states",
                block.index(),
                block.transactions.len(),
                vm_states.len()
            );
        }
    }

    let ledger = LedgerContract::new();
    ledger
        .set_current_block_state(
            &preflight_snapshot,
            &manifest.tip_header.hash(),
            manifest.tip_height,
        )
        .map_err(|e| anyhow::anyhow!("seed preflight current block pointer: {e}"))?;

    let max_traceable = ledger
        .max_traceable_blocks_snapshot(&preflight_snapshot, settings)
        .map_err(|e| anyhow::anyhow!("read imported MaxTraceableBlocks: {e}"))?;
    let required_start = manifest
        .tip_height
        .saturating_add(1)
        .saturating_sub(max_traceable.max(1))
        .max(1);
    if manifest.anchor_window_start > required_start {
        bail!(
            "NCSP v2 anchor window start {} is shorter than MaxTraceableBlocks {max_traceable} at height {}",
            manifest.anchor_window_start,
            manifest.tip_height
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
                &crate::sync::ncsp::format::EpochRootAnchor {
                    height: manifest.tip_height,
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
            "NCSP v2 import requires a verified committee StateRoot witness at height {}",
            manifest.tip_height
        );
    }

    if manifest.tip_height > 0 {
        verify_tip_header_witness_with_snapshot(
            &preflight_snapshot,
            &manifest.tip_header,
            settings,
        )?;
    }

    Ok(())
}

pub(in crate::sync::ncsp) fn apply_import(
    system: &Arc<NeoSystem>,
    settings: &ProtocolSettings,
    manifest: &NcspV2Manifest,
    state_entries: &[(Vec<u8>, Vec<u8>)],
    anchor_blocks: &[(Block, Vec<u8>)],
    payload: &CompactPayload,
    external_anchors: &[crate::sync::ncsp::external_roots::ExternalTipAnchor],
) -> Result<()> {
    preflight_validate_before_wipe(
        system,
        settings,
        manifest,
        state_entries,
        anchor_blocks,
        payload,
        external_anchors,
    )?;

    if let Some(handlers) = system.state_commit_handlers()
        && handlers.is_async_pipeline_enabled()
    {
        handlers
            .shutdown_async_pipeline(PIPELINE_SHUTDOWN)
            .map_err(|e| anyhow::anyhow!("stop async state-root pipeline: {e}"))?;
    }

    let store = system.store();
    wipe_store(&store)?;
    write_state_entries(&store, state_entries)?;

    let full_state = system
        .state_commit_handlers()
        .is_some_and(|handlers| handlers.is_full_state());
    let (rebuilt, _) = neo_system::state_service::snap_sync::rebuild_mpt_from_sorted_entries(
        &store,
        manifest.tip_height,
        full_state,
        state_entries,
    )
    .map_err(|e| anyhow::anyhow!("rebuild MPT from imported state: {e}"))?;
    if rebuilt.root_hash != manifest.state_root.root_hash {
        bail!(
            "NCSP v2 rebuilt state root {} does not match manifest root {}",
            rebuilt.root_hash,
            manifest.state_root.root_hash
        );
    }

    let mut cache = StoreCache::new_from_store(Arc::clone(&store), false);
    for record in &payload.historical {
        let mut suffix = Vec::with_capacity(HASH_KEY_SUFFIX);
        suffix.push(PREFIX_TRANSACTION);
        suffix.extend_from_slice(record.hash.as_ref());
        let mut value = Vec::with_capacity(5);
        value.push(RECORD_KIND_HASH_ONLY);
        value.extend_from_slice(&record.height.to_le_bytes());
        cache.update(
            StorageKey::from_slice(LEDGER_ID, &suffix),
            StorageItem::from_bytes(value),
        );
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

    let ledger = LedgerContract::new();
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
    let tip_hash = manifest.tip_header.hash();
    ledger
        .set_current_block_state(snapshot.as_ref(), &tip_hash, manifest.tip_height)
        .map_err(|e| anyhow::anyhow!("write current block pointer: {e}"))?;
    let verified_witness = manifest.state_root.witness.clone().or_else(|| {
        external_anchors
            .iter()
            .find_map(|anchor| anchor.witness.clone())
    });
    if let Some(witness) = verified_witness {
        let mut validated = neo_system::state_service::StateRoot::new_current(
            manifest.tip_height,
            manifest.state_root.root_hash,
        );
        validated.witness = Some(witness);
        neo_system::state_service::commit_handlers::stage_validated_state_root_record(
            &cache, &validated,
        )
        .map_err(|e| anyhow::anyhow!("stage validated tip state root: {e}"))?;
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
        handlers
            .recover_from_storage()
            .map_err(|e| anyhow::anyhow!("recover state service after NCSP v2 import: {e}"))?;
        handlers.undo_ring().clear();
    }
    system.clear_execution_caches_after_state_import();
    system
        .reanchor_runtime_caches_to_store_tip()
        .map_err(|e| anyhow::anyhow!("reanchor runtime caches: {e}"))?;
    if let Ok(Some(tracker)) =
        system.get_service::<neo_rpc_server::tokens_tracker::TokensTrackerService>()
    {
        // The tracker may already exist even when the chain database was empty.
        // decode_kv_records checked strict ordering across frames. Only visit
        // the two account ranges, without scanning the chain store a second time.
        let bootstrapped = tracker
            .bootstrap_native_balances_from_import(manifest.tip_height, |prefix| {
                let start = state_entries.partition_point(|(key, _)| key.as_slice() < prefix);
                let tail = &state_entries[start..];
                let len = tail.partition_point(|(key, _)| key.starts_with(prefix));
                &tail[..len]
            })
            .map_err(|e| anyhow::anyhow!("bootstrap TokensTracker native balances: {e}"))?;
        tracing::info!(
            target: "neo",
            tip_height = manifest.tip_height,
            native_balances = bootstrapped,
            "bootstrapped TokensTracker native NEO/GAS balances after NCSP v2 import"
        );
    }
    match store.try_flush_durable() {
        Ok(()) => {}
        Err(neo_storage::error::StorageError::InvalidOperation { .. }) => {}
        Err(e) => bail!("durable flush after NCSP v2 import: {e}"),
    }
    Ok(())
}
