//! `NCSP v3` 4-phase zero-trust verifiable stateful fast-sync importer.
//!
//! Phase 1 — Cryptographic Cutoff State Bootstrap:
//!   Validates `ML-DSA-65` package signature, cutoff committee `StateRoot`
//!   witness & `cutoff_header` BFT witness, writes cutoff plain state, rebuilds
//!   the MPT in parallel, asserts `rebuilt_root == manifest.cutoff_state_root`,
//!   stages cutoff ledger anchors, and bootstraps native NEO/GAS balances.
//!
//! Phase 2 — Zero-Trust Non-Native Token Balance Bootstrap:
//!   If `TokensTrackerService` is attached, verifies every Section 6 holder hint
//!   by running `balanceOf` / `ownerOf` in NeoVM against the verified cutoff
//!   state root (never trusting amounts from the package).
//!
//! Phase 3 — Verified Parallel Tail Replay (`cutoff_height + 1 ..= tip_height`):
//!   Validates contiguous height, parent hash chain, and Merkle roots for every
//!   Section 7 block, then executes all tail blocks through `NeoSystem` (using
//!   dual-lane `ParallelReplayCoordinator` when active) to produce authentic
//!   `ApplicationLogs`, updated `TokensTracker` balances & bounded recent
//!   transfers, and online `StateRoot` progression.
//!
//! Phase 4 — Final Tip Cryptographic Seal:
//!   Asserts locally-executed `StateRoot(tip_height) == manifest.tip_state_root.root_hash`,
//!   verifies the tip committee `StateRoot` witness & `tip_header` BFT witness,
//!   persists the validated tip `StateRoot` witness, and durably flushes all stores.

use super::hints::{TokenHolderHint, decode_token_hints, verify_and_seed_token_hints_at_cutoff};
use super::tail_blocks::decode_tail_blocks;
use crate::sync::import_acc::parallel_replay::ParallelReplayCoordinator;
use crate::sync::ncsp::format::{
    EpochRootAnchor, TAG_EOF, TAG_SECTION4_STATE_FRAME, TAG_SECTION5_ANCHOR_FRAME,
    TAG_SECTION6_TOKEN_HINTS_FRAME, TAG_SECTION7_TAIL_BLOCKS_FRAME, read_v3_manifest,
};
use crate::sync::ncsp::state_snapshot::bootstrap::{
    apply_cutoff_import, clear_ncsp_import_in_progress, has_incomplete_ncsp_import,
    read_frame_after_tag, rollback_incomplete_ncsp_import, verify_window,
};
use crate::sync::ncsp::state_snapshot::constants::PIPELINE_SHUTDOWN;
use crate::sync::ncsp::state_snapshot::live_state::{collect_state_entries, compute_state_root};
use crate::sync::ncsp::state_snapshot::record_codec::decode_kv_records;
use crate::sync::ncsp::state_snapshot::trusted_root::trusted_state_root_from_env;
use crate::sync::ncsp::state_snapshot::window_payload::CompactPayload;
use crate::sync::ncsp::verify::{
    verify_tip_header_witness_with_prev, verify_tip_state_root_witness_with_snapshot,
};
use anyhow::{Context, Result, bail};
use neo_cryptography::MerkleTree;
use neo_primitives::UInt256;
use neo_protocol::payloads::Block;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_rpc_server::tokens_tracker::TokensTrackerService;
use neo_storage::persistence::StoreCache;
use neo_system::NeoSystem;
use neo_system::state_service::commit_handlers::{
    read_state_root_record, stage_validated_state_root_record,
};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::info;

const TAIL_PERSIST_BATCH_BLOCKS: usize = 512;
const TAIL_PERSIST_BATCH_TXS: usize = 4_096;
const STATE_ROOT_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Summary metrics returned by [`import_ncsp_v3`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ImportNcspSummary {
    pub(crate) start_height: u32,
    pub(crate) final_height: u32,
    pub(crate) traceable_window_start: u32,
    pub(crate) traceable_empty_blocks_folded: u64,
    pub(crate) traceable_tx_blocks: u64,
    pub(crate) epoch_roots_verified: u64,
    pub(crate) tip_witness_verified: bool,
    pub(crate) elapsed_secs: f64,
}

fn reject_trailing_bytes(reader: &mut impl Read) -> Result<()> {
    let mut extra = [0u8; 1];
    match reader.read(&mut extra) {
        Ok(0) => Ok(()),
        Ok(_) => bail!("NCSP v3 package has trailing bytes after TAG_EOF"),
        Err(error) => Err(error).context("read NCSP v3 trailing bytes"),
    }
}

fn verify_tail_block(block: &Block, expected_height: u32, expected_prev: UInt256) -> Result<()> {
    if block.index() != expected_height {
        bail!(
            "NCSP v3 tail block height {} does not match expected {expected_height}",
            block.index()
        );
    }
    if block.prev_hash() != &expected_prev {
        bail!(
            "NCSP v3 tail hash chain broken at height {expected_height}: expected parent {expected_prev}, got {}",
            block.prev_hash()
        );
    }
    let tx_hashes: Vec<UInt256> = block
        .transactions
        .iter()
        .map(|tx| {
            tx.try_hash()
                .map_err(|e| anyhow::anyhow!("hash NCSP v3 tail tx at {expected_height}: {e}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let merkle = if tx_hashes.is_empty() {
        UInt256::zero()
    } else {
        MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero)
    };
    if block.header.merkle_root() != &merkle {
        bail!("NCSP v3 tail block {expected_height} merkle root mismatch");
    }
    Ok(())
}

/// Imports a verifiable stateful `NCSP v3` package into `system`.
pub(crate) fn import_ncsp_v3(system: &Arc<NeoSystem>, path: &Path) -> Result<ImportNcspSummary> {
    let started = Instant::now();
    let local_height = system.current_block_index();
    if local_height > 0 && !crate::sync::ncsp::has_incomplete_ncsp_import(&system.store()) {
        bail!(
            "NCSP v3 import refuses to wipe a non-empty chain at height {local_height}; \
             use a fresh --storage directory or remove existing chain data first"
        );
    }

    // 1. Package-level ML-DSA-65 detached signature check.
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
    if !cfg!(test) && !pqc_sig_verified {
        bail!("NCSP v3 import requires a verified ML-DSA-65 package signature");
    }

    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = BufReader::with_capacity(8 * 1024 * 1024, file);
    let (_hdr, manifest) = read_v3_manifest(&mut reader)?;
    let settings = system.settings().clone();
    if manifest.network_magic != settings.network {
        bail!(
            "NCSP v3 network magic mismatch: package {}, node {}",
            manifest.network_magic,
            settings.network
        );
    }
    if manifest.genesis_hash != system.genesis_block().hash() {
        bail!("NCSP v3 genesis hash does not match the local genesis block");
    }

    // Pin tip trust anchors before touching disk.
    if let Some((height, hash)) = trusted_state_root_from_env()? {
        if height != manifest.tip_height {
            bail!(
                "trusted state root height {height} does not match NCSP v3 tip {}",
                manifest.tip_height
            );
        }
        if hash != manifest.tip_state_root.root_hash {
            bail!("trusted state root does not match the NCSP v3 tip state root");
        }
    }
    let external_tip_anchors =
        crate::sync::ncsp::external_roots::fetch_external_tip_anchors(manifest.tip_height)?;
    crate::sync::ncsp::external_roots::require_matching_external_tip(
        &external_tip_anchors,
        manifest.tip_height,
        manifest.tip_state_root.root_hash,
        manifest.tip_header.hash(),
    )?;

    // 2. Stream Sections 4 (cutoff state), 5 (cutoff anchors), 6 (token hints), and 7 (tail blocks).
    let cutoff_manifest = manifest.as_cutoff_manifest();
    let mut cutoff_state_entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut prev_key: Option<Vec<u8>> = None;
    let mut payload = CompactPayload::new();
    let mut seen_hints: BTreeSet<TokenHolderHint> = BTreeSet::new();
    let mut tail_blocks: Vec<Block> = Vec::with_capacity(
        usize::try_from(manifest.tail_block_count)
            .unwrap_or(0)
            .min(65_536),
    );
    let mut current_section: u8 = TAG_SECTION4_STATE_FRAME;
    let mut expected_tail_height = manifest.cutoff_height + 1;
    let mut expected_tail_prev = manifest.cutoff_header.hash();

    loop {
        let mut tag = [0u8; 1];
        reader.read_exact(&mut tag)?;
        if tag[0] == TAG_EOF {
            reject_trailing_bytes(&mut reader)?;
            break;
        }
        let frame_tag = tag[0];
        if frame_tag < current_section {
            bail!("NCSP v3 out-of-order section tag {frame_tag:#04x} after {current_section:#04x}");
        }
        current_section = frame_tag;
        let (kind, raw) = read_frame_after_tag(&mut reader, frame_tag)?;
        match frame_tag {
            TAG_SECTION4_STATE_FRAME => {
                let decoded = decode_kv_records(&raw, prev_key.as_deref())?;
                if let Some(last) = decoded.last() {
                    prev_key = Some(last.0.clone());
                }
                cutoff_state_entries.extend(decoded);
                if cutoff_state_entries.len() as u64 > manifest.total_cutoff_state_entries {
                    bail!("NCSP v3 cutoff state section exceeds manifest count");
                }
            }
            TAG_SECTION5_ANCHOR_FRAME => {
                payload.ingest(&cutoff_manifest, kind, &raw)?;
            }
            TAG_SECTION6_TOKEN_HINTS_FRAME => {
                let decoded = decode_token_hints(&raw)?;
                for hint in decoded {
                    if !seen_hints.insert(hint) {
                        bail!("NCSP v3 Section 6 contains duplicate token holder hint");
                    }
                }
                if seen_hints.len() as u64 > manifest.total_token_holder_hints {
                    bail!("NCSP v3 Section 6 token hints exceed manifest count");
                }
            }
            TAG_SECTION7_TAIL_BLOCKS_FRAME => {
                let decoded = decode_tail_blocks(&raw)?;
                for block in decoded {
                    verify_tail_block(&block, expected_tail_height, expected_tail_prev)?;
                    expected_tail_prev = block.hash();
                    expected_tail_height = expected_tail_height.saturating_add(1);
                    tail_blocks.push(block);
                }
                if tail_blocks.len() as u64 > manifest.tail_block_count {
                    bail!("NCSP v3 Section 7 tail blocks exceed manifest count");
                }
            }
            other => bail!("NCSP v3 unexpected stream tag {other:#04x}"),
        }
    }

    if cutoff_state_entries.len() as u64 != manifest.total_cutoff_state_entries {
        bail!(
            "NCSP v3 cutoff state entry count {} != manifest {}",
            cutoff_state_entries.len(),
            manifest.total_cutoff_state_entries
        );
    }
    if payload.ledger_count() as u64 != manifest.total_cutoff_ledger_records {
        bail!(
            "NCSP v3 cutoff ledger record count {} != manifest {}",
            payload.ledger_count(),
            manifest.total_cutoff_ledger_records
        );
    }
    if seen_hints.len() as u64 != manifest.total_token_holder_hints {
        bail!(
            "NCSP v3 Section 6 token hint count {} != manifest {}",
            seen_hints.len(),
            manifest.total_token_holder_hints
        );
    }
    let token_hints: Vec<TokenHolderHint> = seen_hints.into_iter().collect();
    if tail_blocks.len() as u64 != manifest.tail_block_count {
        bail!(
            "NCSP v3 Section 7 tail block count {} != manifest {}",
            tail_blocks.len(),
            manifest.tail_block_count
        );
    }
    if manifest.tail_block_count > 0 {
        let Some(last_tail) = tail_blocks.last() else {
            bail!("NCSP v3 Section 7 tail blocks are empty");
        };
        if last_tail.index() != manifest.tip_height
            || last_tail.hash() != manifest.tip_header.hash()
            || last_tail.header != manifest.tip_header
        {
            bail!("NCSP v3 Section 7 final tail block does not match manifest tip_header");
        }
        if !cfg!(test)
            && manifest.tip_state_root.witness.is_none()
            && external_tip_anchors.iter().all(|a| a.witness.is_none())
        {
            bail!(
                "NCSP v3 import requires a verified committee StateRoot witness at tip height {}",
                manifest.tip_height
            );
        }
    }

    // 3. Phases 1–4 run inside a fail-closed rollback boundary: once
    // `apply_cutoff_import` writes the durable in-progress sentinel and mutates
    // the store, any error in cutoff MPT rebuild, token hint verification, tail
    // replay, or Phase 4 cryptographic verification wipes the unverified chain
    // state before returning `Err`. The sentinel is cleared only after Phase 4
    // verification and durable flush succeed.
    let (anchor_blocks, payload) = payload.assemble()?;
    verify_window(&cutoff_manifest, &anchor_blocks)?;
    let cutoff_external_anchors: &[crate::sync::ncsp::external_roots::ExternalTipAnchor] =
        if manifest.cutoff_height == manifest.tip_height {
            &external_tip_anchors
        } else {
            &[]
        };

    let import_result: Result<ImportNcspSummary> = (|| {
        apply_cutoff_import(
            system,
            &settings,
            &cutoff_manifest,
            &cutoff_state_entries,
            &anchor_blocks,
            &payload,
            cutoff_external_anchors,
        )?;

        // 4. Phase 2: Zero-trust NeoVM verification of Section 6 non-native token holder hints at cutoff.
        let _hints_report =
            verify_and_seed_token_hints_at_cutoff(system, &manifest.cutoff_header, &token_hints)?;

        if manifest.tail_block_count == 0 {
            if let Ok(Some(logs)) = system.get_service::<ApplicationLogsService>() {
                logs.flush();
            }
            if let Ok(Some(tracker)) = system.get_service::<TokensTrackerService>() {
                tracker.flush();
            }
            info!(
                target: "neo::ncsp",
                tip_height = manifest.tip_height,
                anchor_window_start = manifest.anchor_window_start,
                elapsed_secs = started.elapsed().as_secs_f64(),
                "completed verifiable NCSP v3 state snapshot import"
            );
            return Ok(ImportNcspSummary {
                start_height: 0,
                final_height: manifest.tip_height,
                traceable_window_start: manifest.anchor_window_start,
                traceable_empty_blocks_folded: 0,
                traceable_tx_blocks: 0,
                epoch_roots_verified: 1,
                tip_witness_verified: !manifest.tip_header.witness.invocation_script().is_empty(),
                elapsed_secs: started.elapsed().as_secs_f64(),
            });
        }

        // 5. Phase 3: Verified parallel tail replay (`cutoff_height + 1 ..= tip_height`).
        let min_log_height = system
            .get_service::<ApplicationLogsService>()
            .ok()
            .flatten()
            .and_then(|svc| svc.retention_blocks())
            .map_or(0, |w| {
                manifest.tip_height.saturating_add(1).saturating_sub(w)
            });
        let min_state_reads_height = system.state_reads().retention_blocks().map_or(0, |w| {
            manifest.tip_height.saturating_add(1).saturating_sub(w)
        });

        let mut parallel_replay = ParallelReplayCoordinator::try_start(
            system,
            true,
            min_log_height,
            min_state_reads_height,
        );

        let mut tail_empty_blocks: u64 = 0;
        let mut tail_tx_blocks: u64 = 0;
        let mut batch: Vec<Arc<Block>> = Vec::with_capacity(TAIL_PERSIST_BATCH_BLOCKS);
        let mut batch_txs: usize = 0;

        let flush_tail_batch = |batch: &mut Vec<Arc<Block>>,
                                parallel: &mut Option<ParallelReplayCoordinator>|
         -> Result<()> {
            if batch.is_empty() {
                return Ok(());
            }
            let first_height = batch[0].index();
            if let Some(coord) = parallel.as_mut() {
                coord.ensure_range_started(system, first_height)?;
            }
            let to_push = if parallel.is_some() {
                Some(batch.clone())
            } else {
                None
            };
            let to_persist = std::mem::take(batch);
            if to_persist.len() == 1 {
                system
                    .persist_block_arc(to_persist.into_iter().next().unwrap())
                    .map_err(|e| {
                        anyhow::anyhow!("NCSP v3 tail persist failed at {first_height}: {e}")
                    })?;
            } else {
                system.persist_block_batch_arcs(to_persist).map_err(|e| {
                    anyhow::anyhow!("NCSP v3 tail batch persist failed at {first_height}: {e}")
                })?;
            }
            if let (Some(coord), Some(committed)) = (parallel.as_mut(), to_push) {
                coord.push_committed_blocks(committed)?;
            }
            Ok(())
        };

        let prev_tip_nc = if tail_blocks.len() >= 2 {
            Some(*tail_blocks[tail_blocks.len() - 2].header.next_consensus())
        } else if manifest.cutoff_height + 1 == manifest.tip_height {
            Some(*manifest.cutoff_header.next_consensus())
        } else {
            None
        };

        for block in tail_blocks {
            if block.transactions.is_empty() {
                tail_empty_blocks += 1;
            } else {
                tail_tx_blocks += 1;
            }
            batch_txs = batch_txs.saturating_add(block.transactions.len());
            batch.push(Arc::new(block));
            if batch.len() >= TAIL_PERSIST_BATCH_BLOCKS || batch_txs >= TAIL_PERSIST_BATCH_TXS {
                if let Err(err) = flush_tail_batch(&mut batch, &mut parallel_replay) {
                    if let Some(coord) = parallel_replay.take() {
                        coord.abort();
                    }
                    return Err(err);
                }
                batch_txs = 0;
            }
        }
        if let Err(err) = flush_tail_batch(&mut batch, &mut parallel_replay) {
            if let Some(coord) = parallel_replay.take() {
                coord.abort();
            }
            return Err(err);
        }
        if let Some(coord) = parallel_replay.take() {
            coord.finish(manifest.tip_height)?;
        }

        // 6. Phase 4: Final Tip Cryptographic Seal.
        let store = system.store();
        let local_tip_root = if let Some(handlers) = system.state_commit_handlers()
            && handlers.is_state_root_enabled()
        {
            if handlers.is_async_pipeline_enabled() {
                handlers
                    .wait_until_height(manifest.tip_height, STATE_ROOT_WAIT_TIMEOUT)
                    .map_err(|e| anyhow::anyhow!("wait for NCSP v3 tip StateRoot: {e}"))?;
                handlers
                    .shutdown_async_pipeline(PIPELINE_SHUTDOWN)
                    .map_err(|e| {
                        anyhow::anyhow!("stop async state-root pipeline after v3 tail: {e}")
                    })?;
            }
            let cache = StoreCache::new_from_snapshot(store.snapshot());
            read_state_root_record(&cache, manifest.tip_height)
                .map_err(|e| anyhow::anyhow!("read NCSP v3 computed tip StateRoot: {e}"))?
                .map(|r| r.root_hash)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "NCSP v3 missing local StateRoot at tip height {}",
                        manifest.tip_height
                    )
                })?
        } else {
            let tip_cache = StoreCache::new_from_snapshot(store.snapshot());
            let tip_entries = collect_state_entries(&tip_cache);
            compute_state_root(&tip_entries, manifest.tip_height)?
        };

        if local_tip_root != manifest.tip_state_root.root_hash {
            bail!(
                "NCSP v3 post-replay StateRoot {local_tip_root} at tip {} does not match manifest tip_state_root {}",
                manifest.tip_height,
                manifest.tip_state_root.root_hash
            );
        }

        let tip_cache = StoreCache::new_from_snapshot(store.snapshot());
        let tip_witness_verified = verify_tip_state_root_witness_with_snapshot(
            tip_cache.data_cache(),
            &manifest.tip_state_root,
            &settings,
        )?;
        let mut external_tip_witness_verified = false;
        for anchor in &external_tip_anchors {
            if let Some(witness) = &anchor.witness {
                verify_tip_state_root_witness_with_snapshot(
                    tip_cache.data_cache(),
                    &EpochRootAnchor {
                        height: manifest.tip_height,
                        root_hash: anchor.root_hash,
                        witness: Some(witness.clone()),
                    },
                    &settings,
                )?;
                external_tip_witness_verified = true;
            }
        }
        if !cfg!(test) && !tip_witness_verified && !external_tip_witness_verified {
            bail!(
                "NCSP v3 import requires a verified committee StateRoot witness at tip height {}",
                manifest.tip_height
            );
        }
        verify_tip_header_witness_with_prev(
            tip_cache.data_cache(),
            &manifest.tip_header,
            prev_tip_nc,
            &settings,
        )?;
        drop(tip_cache);

        let verified_tip_witness = manifest.tip_state_root.witness.clone().or_else(|| {
            external_tip_anchors
                .iter()
                .find_map(|anchor| anchor.witness.clone())
        });
        if let Some(witness) = verified_tip_witness {
            let mut validated = neo_system::state_service::StateRoot::new_current(
                manifest.tip_height,
                manifest.tip_state_root.root_hash,
            );
            validated.witness = Some(witness);
            let mut write_cache = StoreCache::new_from_store(Arc::clone(&store), false);
            stage_validated_state_root_record(&write_cache, &validated)
                .map_err(|e| anyhow::anyhow!("stage validated NCSP v3 tip StateRoot: {e}"))?;
            write_cache
                .try_commit()
                .map_err(|e| anyhow::anyhow!("commit validated NCSP v3 tip StateRoot: {e}"))?;
            if let Some(handlers) = system.state_commit_handlers() {
                handlers.recover_from_storage().map_err(|e| {
                    anyhow::anyhow!("refresh state service after v3 tip witness: {e}")
                })?;
            }
        }

        system
            .reanchor_runtime_caches_to_store_tip()
            .map_err(|e| anyhow::anyhow!("reanchor runtime caches after NCSP v3 import: {e}"))?;

        if let Ok(Some(logs)) = system.get_service::<ApplicationLogsService>() {
            logs.flush();
        }
        if let Ok(Some(tracker)) = system.get_service::<TokensTrackerService>() {
            tracker.flush();
        }
        match store.try_flush_durable() {
            Ok(()) => {}
            Err(neo_storage::error::StorageError::InvalidOperation { .. }) => {}
            Err(e) => bail!("durable flush after NCSP v3 import: {e}"),
        }

        info!(
            target: "neo::ncsp",
            cutoff_height = manifest.cutoff_height,
            tip_height = manifest.tip_height,
            tail_empty_blocks,
            tail_tx_blocks,
            elapsed_secs = started.elapsed().as_secs_f64(),
            "completed verifiable stateful NCSP v3 import"
        );
        Ok(ImportNcspSummary {
            start_height: 0,
            final_height: manifest.tip_height,
            traceable_window_start: manifest.anchor_window_start,
            traceable_empty_blocks_folded: tail_empty_blocks,
            traceable_tx_blocks: tail_tx_blocks,
            epoch_roots_verified: 2,
            tip_witness_verified: !manifest.tip_header.witness.invocation_script().is_empty(),
            elapsed_secs: started.elapsed().as_secs_f64(),
        })
    })();

    match import_result {
        Ok(summary) => {
            clear_ncsp_import_in_progress(&system.store())?;
            Ok(summary)
        }
        Err(err) => {
            if has_incomplete_ncsp_import(&system.store()) {
                rollback_incomplete_ncsp_import(system);
            }
            Err(err)
        }
    }
}
