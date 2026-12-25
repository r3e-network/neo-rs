//! `NCSP v2` state-first exporter.

use super::constants::*;
use super::ledger_records::collect_compact_ledger;
use super::live_state::{collect_state_entries, compute_state_root};
use super::options::{ExportNcspV2Options, ExportNcspV2Report};
use super::record_codec::{write_frame, write_kv_frames};
use crate::sync::ncsp::format::{
    EpochRootAnchor, NcspV2Manifest, TAG_EOF, TAG_SECTION4_STATE_FRAME, TAG_SECTION5_ANCHOR_FRAME,
    write_v2_manifest,
};
use anyhow::{Context, Result, bail};
use neo_execution::LedgerContract;
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::{StoreCache, store::Store};
use neo_system::state_service::commit_handlers::{
    read_state_root_record, read_validated_state_root_record,
};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;
use tracing::info;

pub(in crate::sync::ncsp) fn anchor_window_start(
    tip: u32,
    max_traceable: u32,
    requested: Option<u32>,
) -> Result<u32> {
    let required = max_traceable.max(1);
    if let Some(window) = requested
        && window < required
    {
        bail!("NCSP v2 traceable window {window} is smaller than MaxTraceableBlocks {required}");
    }
    let window = requested.unwrap_or(required).max(required);
    Ok(tip.saturating_add(1).saturating_sub(window).max(1))
}

/// Exports live state at `opts.tip` into an `NCSP v2` package.
pub(crate) fn export_ncsp_v2(
    store: &dyn Store,
    settings: &ProtocolSettings,
    opts: ExportNcspV2Options,
    output_path: &Path,
) -> Result<ExportNcspV2Report> {
    let started = Instant::now();
    let cache = StoreCache::new_from_snapshot(store.snapshot());
    let ledger = LedgerContract::new();
    let tip = ledger
        .current_index(&cache)
        .map_err(|e| anyhow::anyhow!("read tip height: {e}"))?;
    if tip != opts.tip {
        bail!(
            "NCSP v2 export tip {} does not match store tip {tip}",
            opts.tip
        );
    }
    let max_traceable = ledger
        .max_traceable_blocks_snapshot(&cache, settings)
        .map_err(|e| anyhow::anyhow!("read MaxTraceableBlocks: {e}"))?;
    let window_start = anchor_window_start(tip, max_traceable, opts.traceable_window)?;

    let genesis = ledger
        .get_block(&cache, HashOrIndex::Index(0))
        .map_err(|e| anyhow::anyhow!("read genesis: {e}"))?
        .context("missing genesis block")?;
    let tip_block = ledger
        .get_block(&cache, HashOrIndex::Index(tip))
        .map_err(|e| anyhow::anyhow!("read tip block: {e}"))?
        .with_context(|| format!("missing tip block {tip}"))?;
    let window_prev_hash = if window_start <= 1 {
        genesis.hash()
    } else {
        ledger
            .get_block_hash_by_index(&cache, window_start - 1)
            .map_err(|e| anyhow::anyhow!("read window parent hash: {e}"))?
            .with_context(|| format!("missing block hash at {}", window_start - 1))?
    };

    let state_entries = collect_state_entries(&cache);
    let computed_root = compute_state_root(&state_entries, tip)?;
    // Prefer the committee-signed record stored under `PREFIX_VALIDATED_STATE_ROOT`
    // because `PREFIX_STATE_ROOT` intentionally keeps the unsigned local record.
    let validated = read_validated_state_root_record(&cache, tip).ok().flatten();
    let local = read_state_root_record(&cache, tip).ok().flatten();
    let stored = validated.or(local);
    if let Some(record) = &stored
        && record.root_hash != computed_root
    {
        bail!(
            "stored state root {} at height {tip} does not match root {computed_root} rebuilt from plain state",
            record.root_hash
        );
    }
    let state_root = EpochRootAnchor {
        height: tip,
        root_hash: computed_root,
        witness: stored.and_then(|record| record.witness),
    };

    let mut window_headers = Vec::new();
    let mut window_hashes = Vec::new();
    let mut window_txs = Vec::new();
    let packed_heights = if window_start > 1 {
        let mut heights = vec![0u32];
        heights.extend(window_start..=tip);
        heights
    } else {
        (0..=tip).collect()
    };
    for height in packed_heights {
        let block = if height == 0 {
            genesis.clone()
        } else {
            ledger
                .get_block(&cache, HashOrIndex::Index(height))
                .map_err(|e| anyhow::anyhow!("read block {height}: {e}"))?
                .with_context(|| format!("missing block {height} inside anchor window"))?
        };
        let mut hashes = Vec::with_capacity(block.transactions.len());
        for tx in &block.transactions {
            let hash = tx
                .try_hash()
                .map_err(|e| anyhow::anyhow!("hash transaction at {height}: {e}"))?;
            let state = ledger
                .get_transaction_state(&cache, &hash)
                .map_err(|e| anyhow::anyhow!("read transaction state: {e}"))?
                .with_context(|| format!("missing transaction state for {hash}"))?;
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
    let (historical, stubs) = collect_compact_ledger(&cache, window_start)?;
    let ledger_records = historical.len() + window_txs.len() + stubs.len();

    let manifest = NcspV2Manifest {
        network_magic: settings.network,
        genesis_hash: genesis.hash(),
        tip_height: tip,
        tip_header: tip_block.header.clone(),
        state_root,
        anchor_window_start: window_start,
        window_prev_hash,
        total_state_entries: state_entries.len() as u64,
        total_ledger_records: ledger_records as u64,
    };

    let file =
        File::create(output_path).with_context(|| format!("create {}", output_path.display()))?;
    let mut writer = BufWriter::new(file);
    let mut written = write_v2_manifest(&mut writer, &manifest, opts.zstd_level)?;
    written += write_kv_frames(
        &mut writer,
        TAG_SECTION4_STATE_FRAME,
        0,
        &state_entries,
        opts.zstd_level,
    )?;
    // Genesis is stored in its own frame. Its index is not adjacent to `F`
    // when the traceable window starts above height 1, and the column decoder
    // assigns consecutive indices from the frame start.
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
    writer.write_all(&[TAG_EOF])?;
    written += 1;
    writer.flush()?;

    info!(
        target: "neo::ncsp",
        tip,
        window_start,
        state_entries = state_entries.len(),
        ledger_records,
        "exported NCSP v2 state package"
    );
    Ok(ExportNcspV2Report {
        tip_height: tip,
        anchor_window_start: window_start,
        state_entries: state_entries.len() as u64,
        ledger_records: ledger_records as u64,
        window_blocks: window_headers.len() as u64,
        bytes_written: written,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}
