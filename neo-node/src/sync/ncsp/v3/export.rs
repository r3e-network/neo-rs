//! `NCSP v3` verifiable stateful fast-sync exporter.

use super::hints::{TokenHolderHint, collect_token_holder_hints_from_tracker, encode_token_hints};
use super::options::{ExportNcspV3Options, ExportNcspV3Report};
use super::tail_blocks::encode_tail_blocks;
use crate::sync::ncsp::format::{
    EpochRootAnchor, NcspV3Manifest, TAG_EOF, TAG_SECTION4_STATE_FRAME, TAG_SECTION5_ANCHOR_FRAME,
    TAG_SECTION6_TOKEN_HINTS_FRAME, TAG_SECTION7_TAIL_BLOCKS_FRAME, V3_HINTS_FRAME_RECORDS,
    V3_TAIL_FRAME_BLOCKS, V3_TAIL_FRAME_SOFT_BYTES, write_v3_manifest,
};
use crate::sync::ncsp::v2::constants::{
    ANCHOR_KIND_BLOCKS, ANCHOR_KIND_HISTORY, ANCHOR_KIND_STUB, ANCHOR_KIND_WINDOW_TX,
    WINDOW_FRAME_BLOCKS,
};
use crate::sync::ncsp::v2::export::anchor_window_start;
use crate::sync::ncsp::v2::ledger_records::collect_compact_ledger;
use crate::sync::ncsp::v2::live_state::{collect_state_entries, compute_state_root};
use crate::sync::ncsp::v2::record_codec::{write_frame, write_kv_frames};
use anyhow::{Context, Result, bail};
use neo_execution::LedgerContract;
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::{StoreCache, store::Store};
use neo_system::state_service::commit_handlers::{
    read_state_root_record, read_validated_state_root_record,
};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;
use tracing::info;

fn read_state_root_anchor(
    cache: &StoreCache,
    height: u32,
    expected_root: Option<neo_primitives::UInt256>,
) -> Result<EpochRootAnchor> {
    let validated = read_validated_state_root_record(cache, height)
        .ok()
        .flatten();
    let local = read_state_root_record(cache, height).ok().flatten();
    let stored = validated.or(local);
    let root_hash = match (expected_root, &stored) {
        (Some(computed), Some(record)) => {
            if record.root_hash != computed {
                bail!(
                    "stored state root {} at height {height} does not match computed root {computed}",
                    record.root_hash
                );
            }
            computed
        }
        (Some(computed), None) => computed,
        (None, Some(record)) => record.root_hash,
        (None, None) => {
            let entries = collect_state_entries(cache);
            compute_state_root(&entries, height)?
        }
    };
    Ok(EpochRootAnchor {
        height,
        root_hash,
        witness: stored.and_then(|record| record.witness),
    })
}

/// Exports a verifiable stateful `NCSP v3` package using:
/// - `cutoff_store`: chain store stopped at `opts.cutoff_height`,
/// - `tip_store`: chain store at `>= opts.tip_height` (providing full tail
///   blocks `cutoff_height + 1 ..= tip_height` and `tip_state_root`),
/// - `cutoff_tracker_store`: optional `TokensTracker` store to collect
///   non-native Section 6 holder hints (amounts are stripped; importer proves
///   every balance via NeoVM against the verified cutoff state root).
pub(crate) fn export_ncsp_v3(
    cutoff_store: &dyn Store,
    tip_store: &dyn Store,
    cutoff_tracker_store: Option<&dyn Store>,
    settings: &ProtocolSettings,
    opts: ExportNcspV3Options,
    output_path: &Path,
) -> Result<ExportNcspV3Report> {
    let started = Instant::now();
    if opts.cutoff_height == 0 {
        bail!("NCSP v3 export requires cutoff_height > 0");
    }
    if opts.cutoff_height >= opts.tip_height {
        bail!(
            "NCSP v3 export requires cutoff_height ({}) < tip_height ({})",
            opts.cutoff_height,
            opts.tip_height
        );
    }

    let cutoff_cache = StoreCache::new_from_snapshot(cutoff_store.snapshot());
    let tip_cache = StoreCache::new_from_snapshot(tip_store.snapshot());
    let ledger = LedgerContract::new();

    let cutoff_store_tip = ledger
        .current_index(&cutoff_cache)
        .map_err(|e| anyhow::anyhow!("read cutoff store tip: {e}"))?;
    if cutoff_store_tip != opts.cutoff_height {
        bail!(
            "NCSP v3 cutoff store tip {cutoff_store_tip} does not match requested cutoff_height {}",
            opts.cutoff_height
        );
    }
    let tip_store_height = ledger
        .current_index(&tip_cache)
        .map_err(|e| anyhow::anyhow!("read tip store height: {e}"))?;
    if tip_store_height < opts.tip_height {
        bail!(
            "NCSP v3 tip store height {tip_store_height} is below requested tip_height {}",
            opts.tip_height
        );
    }

    let genesis = ledger
        .get_block(&cutoff_cache, HashOrIndex::Index(0))
        .map_err(|e| anyhow::anyhow!("read genesis from cutoff store: {e}"))?
        .context("missing genesis block in cutoff store")?;
    let tip_genesis = ledger
        .get_block(&tip_cache, HashOrIndex::Index(0))
        .map_err(|e| anyhow::anyhow!("read genesis from tip store: {e}"))?
        .context("missing genesis block in tip store")?;
    if genesis.hash() != tip_genesis.hash() {
        bail!("NCSP v3 cutoff store and tip store have different genesis blocks");
    }

    let cutoff_block = ledger
        .get_block(&cutoff_cache, HashOrIndex::Index(opts.cutoff_height))
        .map_err(|e| anyhow::anyhow!("read cutoff block: {e}"))?
        .with_context(|| format!("missing cutoff block {}", opts.cutoff_height))?;
    let tip_block = ledger
        .get_block(&tip_cache, HashOrIndex::Index(opts.tip_height))
        .map_err(|e| anyhow::anyhow!("read tip block: {e}"))?
        .with_context(|| format!("missing tip block {}", opts.tip_height))?;

    let max_traceable = ledger
        .max_traceable_blocks_snapshot(&cutoff_cache, settings)
        .map_err(|e| anyhow::anyhow!("read MaxTraceableBlocks at cutoff: {e}"))?;
    let window_start =
        anchor_window_start(opts.cutoff_height, max_traceable, opts.traceable_window)?;
    let window_prev_hash = if window_start <= 1 {
        genesis.hash()
    } else {
        ledger
            .get_block_hash_by_index(&cutoff_cache, window_start - 1)
            .map_err(|e| anyhow::anyhow!("read cutoff window parent hash: {e}"))?
            .with_context(|| format!("missing block hash at {}", window_start - 1))?
    };

    // 1. Cutoff plain state + StateRoot anchor.
    let cutoff_state_entries = collect_state_entries(&cutoff_cache);
    let computed_cutoff_root = compute_state_root(&cutoff_state_entries, opts.cutoff_height)?;
    let cutoff_state_root = read_state_root_anchor(
        &cutoff_cache,
        opts.cutoff_height,
        Some(computed_cutoff_root),
    )?;

    // 2. Tip StateRoot anchor (if tip_store_height == opts.tip_height we can verify against plain state too).
    let expected_tip_root = if tip_store_height == opts.tip_height {
        let tip_entries = collect_state_entries(&tip_cache);
        Some(compute_state_root(&tip_entries, opts.tip_height)?)
    } else {
        None
    };
    let tip_state_root = read_state_root_anchor(&tip_cache, opts.tip_height, expected_tip_root)?;

    // 3. Cutoff anchor window + compact ledger records.
    let mut window_headers = Vec::new();
    let mut window_hashes = Vec::new();
    let mut window_txs = Vec::new();
    let packed_heights = if window_start > 1 {
        let mut heights = vec![0u32];
        heights.extend(window_start..=opts.cutoff_height);
        heights
    } else {
        (0..=opts.cutoff_height).collect()
    };
    for height in packed_heights {
        let block = if height == 0 {
            genesis.clone()
        } else {
            ledger
                .get_block(&cutoff_cache, HashOrIndex::Index(height))
                .map_err(|e| anyhow::anyhow!("read cutoff anchor block {height}: {e}"))?
                .with_context(|| format!("missing cutoff anchor block {height}"))?
        };
        let mut hashes = Vec::with_capacity(block.transactions.len());
        for tx in &block.transactions {
            let hash = tx
                .try_hash()
                .map_err(|e| anyhow::anyhow!("hash anchor tx at {height}: {e}"))?;
            let state = ledger
                .get_transaction_state(&cutoff_cache, &hash)
                .map_err(|e| anyhow::anyhow!("read anchor tx state: {e}"))?
                .with_context(|| format!("missing anchor tx state for {hash}"))?;
            window_txs.push(crate::sync::ncsp::window_codec::WindowTx {
                hash,
                height,
                vm_state: state.vm_state_raw(),
                unsigned: crate::sync::ncsp::window_codec::unsigned_bytes(tx)?,
            });
            hashes.push(hash);
        }
        window_headers.push(block.header.clone());
        window_hashes.push(hashes);
    }
    let (historical, stubs) = collect_compact_ledger(&cutoff_cache, window_start)?;
    let cutoff_ledger_records = historical.len() + window_txs.len() + stubs.len();

    // 4. Section 6 untrusted non-native token holder hints (deduplicated & sorted).
    let mut all_hints: BTreeSet<TokenHolderHint> = opts.token_holder_hints.into_iter().collect();
    if let Some(tracker_store) = cutoff_tracker_store {
        for hint in collect_token_holder_hints_from_tracker(tracker_store, &cutoff_cache)? {
            all_hints.insert(hint);
        }
    }
    let hints: Vec<TokenHolderHint> = all_hints.into_iter().collect();

    let tail_block_count = u64::from(opts.tip_height - opts.cutoff_height);
    let manifest = NcspV3Manifest {
        network_magic: settings.network,
        genesis_hash: genesis.hash(),
        cutoff_height: opts.cutoff_height,
        cutoff_header: cutoff_block.header.clone(),
        cutoff_state_root,
        tip_height: opts.tip_height,
        tip_header: tip_block.header.clone(),
        tip_state_root,
        anchor_window_start: window_start,
        window_prev_hash,
        total_cutoff_state_entries: cutoff_state_entries.len() as u64,
        total_cutoff_ledger_records: cutoff_ledger_records as u64,
        total_token_holder_hints: hints.len() as u64,
        tail_block_count,
    };

    let file =
        File::create(output_path).with_context(|| format!("create {}", output_path.display()))?;
    let mut writer = BufWriter::new(file);
    let mut written = write_v3_manifest(&mut writer, &manifest, opts.zstd_level)?;

    // Section 4: cutoff plain state.
    written += write_kv_frames(
        &mut writer,
        TAG_SECTION4_STATE_FRAME,
        0,
        &cutoff_state_entries,
        opts.zstd_level,
    )?;

    // Section 5: cutoff anchor window + compact ledger records.
    let genesis_raw = crate::sync::ncsp::window_codec::encode_header_columns(
        &window_headers[..1],
        &window_hashes[..1],
    )?;
    written += write_frame(
        &mut writer,
        TAG_SECTION5_ANCHOR_FRAME,
        ANCHOR_KIND_BLOCKS,
        &genesis_raw,
        opts.zstd_level,
    )?;
    let header_count = window_headers.len();
    let mut offset = 1usize;
    while offset < header_count {
        let end = (offset + WINDOW_FRAME_BLOCKS).min(header_count);
        let raw = crate::sync::ncsp::window_codec::encode_header_columns(
            &window_headers[offset..end],
            &window_hashes[offset..end],
        )?;
        written += write_frame(
            &mut writer,
            TAG_SECTION5_ANCHOR_FRAME,
            ANCHOR_KIND_BLOCKS,
            &raw,
            opts.zstd_level,
        )?;
        offset = end;
    }
    for chunk in window_txs.chunks(WINDOW_FRAME_BLOCKS) {
        let raw = crate::sync::ncsp::window_codec::encode_window_txs(chunk)?;
        written += write_frame(
            &mut writer,
            TAG_SECTION5_ANCHOR_FRAME,
            ANCHOR_KIND_WINDOW_TX,
            &raw,
            opts.zstd_level,
        )?;
    }
    for chunk in historical.chunks(WINDOW_FRAME_BLOCKS) {
        let raw = crate::sync::ncsp::window_codec::encode_historical_hashes(chunk)?;
        written += write_frame(
            &mut writer,
            TAG_SECTION5_ANCHOR_FRAME,
            ANCHOR_KIND_HISTORY,
            &raw,
            opts.zstd_level,
        )?;
    }
    if !stubs.is_empty() {
        let raw = crate::sync::ncsp::window_codec::encode_conflict_stubs(&stubs)?;
        written += write_frame(
            &mut writer,
            TAG_SECTION5_ANCHOR_FRAME,
            ANCHOR_KIND_STUB,
            &raw,
            opts.zstd_level,
        )?;
    }

    // Section 6: untrusted non-native token holder hints at cutoff.
    for chunk in hints.chunks(V3_HINTS_FRAME_RECORDS) {
        let raw = encode_token_hints(chunk)?;
        written += write_frame(
            &mut writer,
            TAG_SECTION6_TOKEN_HINTS_FRAME,
            0,
            &raw,
            opts.zstd_level,
        )?;
    }

    // Section 7: full replayable tail blocks `cutoff_height + 1 ..= tip_height`.
    let mut expected_prev = cutoff_block.hash();
    let mut pending_blocks = Vec::with_capacity(V3_TAIL_FRAME_BLOCKS);
    let mut pending_bytes = 0usize;
    for height in (opts.cutoff_height + 1)..=opts.tip_height {
        let block = ledger
            .get_block(&tip_cache, HashOrIndex::Index(height))
            .map_err(|e| anyhow::anyhow!("read tail block {height}: {e}"))?
            .with_context(|| format!("missing tail block {height} in tip store"))?;
        if block.prev_hash() != &expected_prev {
            bail!(
                "NCSP v3 tail hash chain broken at height {height}: expected parent {expected_prev}, got {}",
                block.prev_hash()
            );
        }
        expected_prev = block.hash();
        let est_size = 256 + block.transactions.len() * 512;
        pending_bytes += est_size;
        pending_blocks.push(block);
        if pending_blocks.len() >= V3_TAIL_FRAME_BLOCKS || pending_bytes >= V3_TAIL_FRAME_SOFT_BYTES
        {
            let raw = encode_tail_blocks(&pending_blocks)?;
            written += write_frame(
                &mut writer,
                TAG_SECTION7_TAIL_BLOCKS_FRAME,
                0,
                &raw,
                opts.zstd_level,
            )?;
            pending_blocks.clear();
            pending_bytes = 0;
        }
    }
    if !pending_blocks.is_empty() {
        let raw = encode_tail_blocks(&pending_blocks)?;
        written += write_frame(
            &mut writer,
            TAG_SECTION7_TAIL_BLOCKS_FRAME,
            0,
            &raw,
            opts.zstd_level,
        )?;
    }
    if expected_prev != tip_block.hash() {
        bail!("NCSP v3 tail chain end hash does not match tip_header hash");
    }

    writer.write_all(&[TAG_EOF])?;
    written += 1;
    writer.flush()?;

    info!(
        target: "neo::ncsp",
        cutoff_height = opts.cutoff_height,
        tip_height = opts.tip_height,
        cutoff_state_entries = cutoff_state_entries.len(),
        cutoff_ledger_records,
        token_holder_hints = hints.len(),
        tail_blocks = tail_block_count,
        bytes_written = written,
        "exported NCSP v3 verifiable stateful fast-sync package"
    );
    Ok(ExportNcspV3Report {
        cutoff_height: opts.cutoff_height,
        tip_height: opts.tip_height,
        anchor_window_start: window_start,
        cutoff_state_entries: cutoff_state_entries.len() as u64,
        cutoff_ledger_records: cutoff_ledger_records as u64,
        token_holder_hints: hints.len() as u64,
        tail_blocks: tail_block_count,
        bytes_written: written,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}
