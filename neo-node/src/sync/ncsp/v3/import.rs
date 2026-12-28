//! `NCSP v3` 4-phase zero-trust verifiable stateful fast-sync importer.
//!
//! Phase 1 — Cryptographic Cutoff State Bootstrap:
//!   Validates `ML-DSA-65` package signature, cutoff StateValidator `StateRoot`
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
//!   verifies the tip StateValidator `StateRoot` witness & `tip_header` BFT witness,
//!   persists the validated tip `StateRoot` witness, and durably flushes all stores.

use super::frame_reader::for_each_frame;
use super::hints::{TokenHolderHint, decode_token_hints, verify_and_seed_token_hints_at_cutoff};
use super::tail_blocks::decode_tail_blocks;
use crate::sync::import_acc::parallel_replay::ParallelReplayCoordinator;
use crate::sync::ncsp::external_roots::fetch_matching_anchors;
use crate::sync::ncsp::finish_stage;
use crate::sync::ncsp::format::{
    EpochRootAnchor, ImportLayout, TAG_SECTION4_STATE_FRAME, TAG_SECTION5_ANCHOR_FRAME,
    TAG_SECTION6_TOKEN_HINTS_FRAME, TAG_SECTION7_TAIL_BLOCKS_FRAME, read_manifest,
};
use crate::sync::ncsp::state_snapshot::bootstrap::{
    apply_cutoff_import, has_incomplete_ncsp_import, rollback_incomplete_ncsp_import,
    verify_next_block, verify_window,
};
use crate::sync::ncsp::state_snapshot::constants::PIPELINE_SHUTDOWN;
use crate::sync::ncsp::state_snapshot::live_state::{collect_state_entries, compute_state_root};
use crate::sync::ncsp::state_snapshot::record_codec::decode_kv_records;
use crate::sync::ncsp::state_snapshot::trusted_root::trusted_state_root_from_env;
use crate::sync::ncsp::state_snapshot::window_payload::CompactPayload;
use crate::sync::ncsp::verify::{
    verify_tip_header_witness_with_prev, verify_tip_state_root_witness_with_snapshot,
};
use crate::sync::progress::{Phase, SyncKind, SyncProgress, Unit};
use anyhow::{Context, Result, bail};
use neo_protocol::payloads::Block;
use neo_rpc_server::application_logs::ApplicationLogsService;
use neo_storage::persistence::StoreCache;
use neo_system::NeoSystem;
use neo_system::state_service::commit_handlers::{
    read_state_root_record, stage_validated_state_root_record,
};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufReader, Seek};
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

/// Imports a verifiable stateful `NCSP v3` package into `system`.
pub(crate) fn import_ncsp_v3(system: &Arc<NeoSystem>, path: &Path) -> Result<ImportNcspSummary> {
    let progress = SyncProgress::of(system);
    progress.begin(SyncKind::NcspV3, Phase::VerifyingSignature);
    import_package(system, path, ImportLayout::V3, &progress)
}

pub(in crate::sync) fn import_downloaded_ncsp(
    system: &Arc<NeoSystem>,
    path: &Path,
    layout: ImportLayout,
) -> Result<ImportNcspSummary> {
    let progress = SyncProgress::of(system);
    let kind = match layout {
        ImportLayout::Mainnet15929943 => SyncKind::NcspV2,
        ImportLayout::V3 => SyncKind::NcspV3,
    };
    // A normal fast sync already entered this phase when fetching the
    // detached signature. Keep its timer, catalog target and download count.
    if progress
        .snapshot()
        .is_none_or(|event| event.kind != kind || event.phase != Phase::VerifyingSignature)
    {
        progress.begin(kind, Phase::VerifyingSignature);
    }
    import_package(system, path, layout, &progress)
}

fn import_package(
    system: &Arc<NeoSystem>,
    path: &Path,
    layout: ImportLayout,
    progress: &SyncProgress,
) -> Result<ImportNcspSummary> {
    let started = Instant::now();
    let mut stage = started;
    let local_height = system.current_block_index();
    if local_height > 0 && !crate::sync::ncsp::has_incomplete_ncsp_import(&system.store()) {
        bail!(
            "NCSP v3 import refuses to wipe a non-empty chain at height {local_height}; \
             use a fresh --storage directory or remove existing chain data first"
        );
    }

    // 1. Package-level ML-DSA-65 detached signature check.
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let pinned_pk = if cfg!(test) && layout == ImportLayout::V3 {
        crate::sync::ncsp::detached_signature::pinned_pubkey_from_env()?
    } else {
        Some(crate::sync::ncsp::published_trust::import_verifying_pubkey()?)
    };
    if let Some(pinned_pk) = pinned_pk {
        if layout == ImportLayout::Mainnet15929943
            && (file.metadata()?.len() != ImportLayout::CUTOFF_BYTES
                || pinned_pk != crate::sync::ncsp::published_trust::published_ml_dsa_pubkey()?)
        {
            bail!("published MainNet cutoff requires the original length and publisher key");
        }
        let mut sig_path = path.as_os_str().to_os_string();
        sig_path.push(".sig");
        let digest = crate::sync::ncsp::detached_signature::verify_open_package(
            &file,
            Path::new(&sig_path),
            &pinned_pk,
        )?;
        if layout == ImportLayout::Mainnet15929943
            && neo_cryptography::Hex::encode(digest) != ImportLayout::CUTOFF_SHA256
        {
            bail!("published MainNet cutoff does not match the pinned SHA-256");
        }
        file.rewind().context("rewind verified NCSP package")?;
        if layout == ImportLayout::Mainnet15929943 {
            info!(
                height = ImportLayout::CUTOFF_HEIGHT,
                "verified pinned MainNet NCSP v2 checkpoint; importing without hints or tail"
            );
        }
    }

    let mut reader = BufReader::with_capacity(8 * 1024 * 1024, file);
    let (_hdr, manifest) = read_manifest(&mut reader, layout)?;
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
    finish_stage(&mut stage, "verify_package");
    progress.target_height(manifest.tip_height);
    progress.phase(Phase::CheckingReferences);
    let external_tip_anchors =
        fetch_matching_anchors(&manifest.tip_state_root, manifest.tip_header.hash())?;
    // An offline export may have a computed cutoff root but no stored
    // StateValidator witness. A distinct tip witness cannot authenticate it.
    let cutoff_evidence;
    let cutoff_external_anchors = if manifest.cutoff_height == manifest.tip_height {
        external_tip_anchors.as_slice()
    } else if manifest.cutoff_state_root.witness.is_none() {
        cutoff_evidence =
            fetch_matching_anchors(&manifest.cutoff_state_root, manifest.cutoff_header.hash())
                .with_context(|| {
                    format!(
                        "obtain NCSP cutoff witness at height {}",
                        manifest.cutoff_height
                    )
                })?;
        cutoff_evidence.as_slice()
    } else {
        &[]
    };
    finish_stage(&mut stage, "check_rpc_anchors");
    info!(
        target: "neo::ncsp",
        version = layout.version(),
        cutoff = manifest.cutoff_height,
        tip = manifest.tip_height,
        state_entries = manifest.total_cutoff_state_entries,
        ledger_records = manifest.total_cutoff_ledger_records,
        tail_blocks = manifest.tail_block_count,
        "verified NCSP import plan"
    );

    // 2. Stream Sections 4 (cutoff state), 5 (cutoff anchors), 6 (token hints), and 7 (tail blocks).
    let cutoff_manifest = manifest.as_cutoff_manifest();
    let mut cutoff_state_entries = Vec::with_capacity(
        usize::try_from(manifest.total_cutoff_state_entries)?
            .min(crate::sync::ncsp::format::STATE_FRAME_RECORDS),
    );
    let mut payload = CompactPayload::new();
    let mut seen_hints: BTreeSet<TokenHolderHint> = BTreeSet::new();
    let mut tail_blocks: Vec<Block> = Vec::with_capacity(
        usize::try_from(manifest.tail_block_count)
            .unwrap_or(0)
            .min(65_536),
    );
    // The validated anchor range starts above zero. Include genesis once
    // and both endpoints of the window. The manifest's ledger record count
    // includes hashes, transaction rows and stubs but excludes these headers.
    let headers = u64::from(manifest.cutoff_height - manifest.anchor_window_start) + 2;
    let rows = manifest.total_cutoff_state_entries
        + manifest.total_cutoff_ledger_records
        + headers
        + manifest.total_token_holder_hints
        + manifest.tail_block_count;
    progress.update(Phase::Extracting, Unit::Rows, 0, Some(rows));
    // Each section is consumed in order. The next frame may be decompressed
    // while its predecessor is being checked, before any store mutation.
    for_each_frame(reader, |frame_tag, kind, raw| {
        if layout == ImportLayout::Mainnet15929943 && frame_tag > TAG_SECTION5_ANCHOR_FRAME {
            bail!("unexpected section after the published MainNet cutoff");
        }
        match frame_tag {
            TAG_SECTION4_STATE_FRAME => decode_kv_records(
                &raw,
                &mut cutoff_state_entries,
                manifest.total_cutoff_state_entries,
            )?,
            TAG_SECTION5_ANCHOR_FRAME => {
                payload.ingest(&cutoff_manifest, kind, &raw)?;
                if payload.ledger_count() as u64 > manifest.total_cutoff_ledger_records {
                    bail!("NCSP v3 cutoff ledger section exceeds manifest count");
                }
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
                    let previous = tail_blocks
                        .last()
                        .map_or(&manifest.cutoff_header, |b| &b.header);
                    verify_next_block(&block, previous, &settings)?;
                    tail_blocks.push(block);
                }
                if tail_blocks.len() as u64 > manifest.tail_block_count {
                    bail!("NCSP v3 Section 7 tail blocks exceed manifest count");
                }
            }
            other => bail!("NCSP v3 unexpected stream tag {other:#04x}"),
        }
        // Count only the successfully consumed frame, never read-ahead.
        let decoded = cutoff_state_entries.len() as u64
            + payload.ledger_count() as u64
            + payload.block_count() as u64
            + seen_hints.len() as u64
            + tail_blocks.len() as u64;
        progress.update(Phase::Extracting, Unit::Rows, decoded, Some(rows));
        Ok(())
    })?;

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
                "NCSP v3 import requires a verified StateValidator witness at tip height {}",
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
    finish_stage(&mut stage, "decode_frames");
    progress.phase(Phase::CheckingLedger);
    let mut anchor_blocks = payload.take_window()?;
    verify_window(&cutoff_manifest, &anchor_blocks, &settings)?;
    finish_stage(&mut stage, "verify_window");
    payload.sort_history_for_storage();
    finish_stage(&mut stage, "sort_history");
    let mut hints_report = super::hints::VerifiedTokenHintsReport::default();
    let import_result: Result<(u64, u64, bool)> = (|| {
        apply_cutoff_import(
            system,
            &settings,
            &cutoff_manifest,
            &cutoff_state_entries,
            &mut anchor_blocks,
            &payload,
            cutoff_external_anchors,
        )?;

        stage = Instant::now();
        // Release cutoff data before starting the tail replay workers.
        drop((cutoff_state_entries, anchor_blocks, payload));

        // 4. Phase 2: Zero-trust NeoVM verification of Section 6 non-native token holder hints at cutoff.
        hints_report =
            verify_and_seed_token_hints_at_cutoff(system, &manifest.cutoff_header, &token_hints)?;
        drop(token_hints);
        finish_stage(&mut stage, "release_cutoff_and_seed_hints");

        if manifest.tail_block_count == 0 {
            if let Some(logs) = system.get_service::<ApplicationLogsService>()?
                && logs.settings().enabled
                && !logs.is_disabled()
            {
                logs.record_ncsp_anchor(manifest.cutoff_height, &manifest.cutoff_header.hash())
                    .map_err(anyhow::Error::msg)
                    .context("persist verified NCSP cutoff in ApplicationLogs")?;
            }
            // The cutoff is the tip. Only its verified StateRoot (possibly
            // supplied by an RPC) advances the durable validation cursor.
            let verified = neo_system::state_service::read_validated_root_cursor(
                &system.try_read_snapshot()?,
            )? == Some(manifest.tip_height);
            return Ok((0, 0, verified));
        }

        // 5. Phase 3: Verified parallel tail replay (`cutoff_height + 1 ..= tip_height`).
        let report_replay = |height| {
            progress.update(
                Phase::Replaying,
                Unit::Blocks,
                u64::from(height),
                Some(u64::from(manifest.tip_height)),
            );
        };
        report_replay(manifest.cutoff_height);
        let min_log_height = system
            .get_service::<ApplicationLogsService>()
            .ok()
            .flatten()
            .and_then(|svc| svc.retention_blocks())
            .map_or(0, |w| manifest.tip_height.saturating_sub(w - 1));
        let min_state_reads_height = system
            .state_reads()
            .retention_blocks()
            .map_or(0, |w| manifest.tip_height.saturating_sub(w - 1));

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
            let Some(last_height) = batch.last().map(|block| block.index()) else {
                return Ok(());
            };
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
            report_replay(last_height);
            Ok(())
        };

        let prev_tip_nc = if tail_blocks.len() >= 2 {
            Some(*tail_blocks[tail_blocks.len() - 2].header.next_consensus())
        } else if tail_blocks.len() == 1 {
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

        finish_stage(&mut stage, "replay_tail");
        // 6. Phase 4: Final Tip Cryptographic Seal.
        progress.phase(Phase::VerifyingState);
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
        let mut tip_witness_verified = verify_tip_state_root_witness_with_snapshot(
            tip_cache.data_cache(),
            &manifest.tip_state_root,
            &settings,
        )?;
        for anchor in &external_tip_anchors {
            if let Some(witness) = &anchor.witness {
                tip_witness_verified |= verify_tip_state_root_witness_with_snapshot(
                    tip_cache.data_cache(),
                    &EpochRootAnchor {
                        height: manifest.tip_height,
                        root_hash: anchor.root_hash,
                        witness: Some(witness.clone()),
                    },
                    &settings,
                )?;
            }
        }
        if !cfg!(test) && !tip_witness_verified {
            bail!(
                "NCSP v3 import requires a verified StateValidator witness at tip height {}",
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
        if let Some(witness) = verified_tip_witness.filter(|_| tip_witness_verified) {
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

        crate::sync::ncsp::state_snapshot::bootstrap::refresh_root_progress(system)?;
        system
            .reanchor_runtime_caches_to_store_tip()
            .map_err(|e| anyhow::anyhow!("reanchor runtime caches after NCSP v3 import: {e}"))?;

        Ok((tail_empty_blocks, tail_tx_blocks, tip_witness_verified))
    })();

    let import_result = import_result.and_then(|counts| {
        progress.phase(Phase::Flushing);
        crate::sync::ncsp::history::flush_indexes(system)?;
        let history = crate::sync::ncsp::history::compact_history(
            system,
            &manifest,
            layout.version(),
            &hints_report,
        )?;
        crate::sync::ncsp::history::publish(system, &history)?;
        Ok(counts)
    });
    let (tail_empty_blocks, tail_tx_blocks, tip_witness_verified) = match import_result {
        Ok(counts) => counts,
        Err(err) => {
            if has_incomplete_ncsp_import(&system.store()) {
                rollback_incomplete_ncsp_import(system);
            }
            return Err(err);
        }
    };
    finish_stage(&mut stage, "finalize_import");
    let elapsed_secs = started.elapsed().as_secs_f64();
    info!(
        target: "neo::ncsp",
        cutoff_height = manifest.cutoff_height,
        tip_height = manifest.tip_height,
        anchor_window_start = manifest.anchor_window_start,
        tail_empty_blocks,
        tail_tx_blocks,
        elapsed_secs,
        "completed verifiable NCSP v{} state snapshot import", layout.version()
    );
    Ok(ImportNcspSummary {
        start_height: 0,
        final_height: manifest.tip_height,
        traceable_window_start: manifest.anchor_window_start,
        traceable_empty_blocks_folded: tail_empty_blocks,
        traceable_tx_blocks: tail_tx_blocks,
        epoch_roots_verified: if manifest.tail_block_count == 0 { 1 } else { 2 },
        tip_witness_verified,
        elapsed_secs,
    })
}
