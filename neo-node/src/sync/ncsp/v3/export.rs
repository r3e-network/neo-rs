//! `NCSP v3` verifiable stateful fast-sync exporter.

use super::hints::{TokenHolderHint, collect_token_holder_hints_from_tracker, encode_token_hints};
use super::options::{ExportNcspV3Options, ExportNcspV3Report};
use super::tail_blocks::encode_tail_blocks;
use crate::sync::ncsp::format::{
    EpochRootAnchor, NcspV3Manifest, TAG_EOF, TAG_SECTION4_STATE_FRAME, TAG_SECTION5_ANCHOR_FRAME,
    TAG_SECTION6_TOKEN_HINTS_FRAME, TAG_SECTION7_TAIL_BLOCKS_FRAME, V3_HINTS_FRAME_RECORDS,
    V3_TAIL_FRAME_BLOCKS, V3_TAIL_FRAME_SOFT_BYTES, write_v3_manifest,
};
use crate::sync::ncsp::state_snapshot::bootstrap::{anchor_window_start, verify_ledger_vm_states};
use crate::sync::ncsp::state_snapshot::constants::{
    ANCHOR_KIND_BLOCKS, ANCHOR_KIND_HISTORY, ANCHOR_KIND_STUB, ANCHOR_KIND_WINDOW_TX,
    SECTION_FRAME_SOFT_BYTES, WINDOW_FRAME_BLOCKS,
};
use crate::sync::ncsp::state_snapshot::ledger_records::collect_compact_ledger;
use crate::sync::ncsp::state_snapshot::live_state::{collect_state_entries, compute_state_root};
use crate::sync::ncsp::state_snapshot::record_codec::{write_frame, write_kv_frames};
use crate::sync::ncsp::verify::find_persisted_v1_verification_script_for_signer;
use anyhow::{Context, Result, bail};
use neo_execution::LedgerContract;
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_primitives::codec::Serializable;
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::{StoreCache, store::Store};
use neo_system::state_service::commit_handlers::{
    read_state_root_record, read_validated_state_root_record,
};
use std::collections::BTreeSet;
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
        (None, None) => bail!(
            "tip store has no persisted StateRoot record at requested height {height}; \
             enable StateService on the tip store or export at tip_store_height"
        ),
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
    if opts.cutoff_height > opts.tip_height {
        bail!(
            "NCSP v3 export requires cutoff_height ({}) <= tip_height ({})",
            opts.cutoff_height,
            opts.tip_height
        );
    }

    let cutoff_snapshot = cutoff_store
        .try_snapshot()
        .context("open NCSP cutoff snapshot")?;
    let cutoff_cache = StoreCache::new_from_snapshot(cutoff_snapshot.clone());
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
    let genesis_hash = genesis.hash();
    if genesis_hash != tip_genesis.hash() {
        bail!("NCSP v3 cutoff store and tip store have different genesis blocks");
    }

    let mut cutoff_block = ledger
        .get_block(&cutoff_cache, HashOrIndex::Index(opts.cutoff_height))
        .map_err(|e| anyhow::anyhow!("read cutoff block: {e}"))?
        .with_context(|| format!("missing cutoff block {}", opts.cutoff_height))?;
    // When `cutoff_block` is a scriptless Neo v3.11.6 version-1 header
    // at a committee-rotation height, Section 5 columnar headers strip witnesses so
    // the importer cannot walk preceding anchor headers to recover the outgoing
    // committee's redeem script. Hydrate `cutoff_header.witness` from `cutoff_cache`
    // (`Header::hash()` excludes witness, so block/parent hashes remain identical).
    if cutoff_block.header.version() >= 1
        && cutoff_block.header.witness.verification_script().is_empty()
        && opts.cutoff_height > 0
        && let Some(prev_block) = ledger
            .get_block(&cutoff_cache, HashOrIndex::Index(opts.cutoff_height - 1))
            .map_err(|e| anyhow::anyhow!("read cutoff parent block: {e}"))?
        && let Some(script) = find_persisted_v1_verification_script_for_signer(
            cutoff_cache.data_cache(),
            opts.cutoff_height - 1,
            cutoff_block.header.prev_hash(),
            prev_block.header.next_consensus(),
        )
    {
        cutoff_block.header.witness = neo_protocol::payloads::Witness::new_with_scripts(
            cutoff_block.header.witness.invocation_script().to_vec(),
            script,
        );
    }
    let tip_block = if opts.cutoff_height == opts.tip_height {
        cutoff_block.clone()
    } else {
        ledger
            .get_block(&tip_cache, HashOrIndex::Index(opts.tip_height))
            .map_err(|e| anyhow::anyhow!("read tip block: {e}"))?
            .with_context(|| format!("missing tip block {}", opts.tip_height))?
    };

    let max_traceable = ledger
        .max_traceable_blocks_snapshot(&cutoff_cache, settings)
        .map_err(|e| anyhow::anyhow!("read MaxTraceableBlocks at cutoff: {e}"))?;
    let window_start =
        anchor_window_start(opts.cutoff_height, max_traceable, opts.traceable_window)?;
    // Oracle callbacks can still depend on a signer before the normal window.
    let window_start =
        crate::sync::ncsp::oracle::required_window_start(cutoff_cache.data_cache(), window_start)?;
    let window_prev_hash = if window_start <= 1 {
        genesis_hash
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

    // 2. Tip StateRoot anchor (reused directly when cutoff_height == tip_height).
    let tip_state_root = if opts.cutoff_height == opts.tip_height {
        cutoff_state_root.clone()
    } else {
        let expected_tip_root = if tip_store_height == opts.tip_height {
            let tip_entries = collect_state_entries(&tip_cache);
            Some(compute_state_root(&tip_entries, opts.tip_height)?)
        } else {
            None
        };
        read_state_root_anchor(&tip_cache, opts.tip_height, expected_tip_root)?
    };

    // 3. Cutoff anchor window + compact ledger records.
    // The window is inclusive and starts at height >= 1. Genesis is separate.
    let window_len = usize::try_from(u64::from(opts.cutoff_height - window_start) + 2)?;
    let mut window_headers = Vec::new();
    let mut window_hashes = Vec::new();
    window_headers.try_reserve_exact(window_len)?;
    window_hashes.try_reserve_exact(window_len)?;
    let mut window_txs = Vec::new();
    let mut push_anchor = |height: u32, mut block: neo_protocol::payloads::Block| -> Result<()> {
        let mut hashes = Vec::with_capacity(block.transactions.len());
        for tx in &block.transactions {
            let hash = tx
                .try_hash()
                .map_err(|e| anyhow::anyhow!("hash anchor tx at {height}: {e}"))?;
            let state = ledger
                .get_transaction_state(&cutoff_cache, &hash)
                .map_err(|e| anyhow::anyhow!("read anchor tx state: {e}"))?
                .with_context(|| format!("missing anchor tx state for {hash}"))?;
            verify_ledger_vm_states(settings, height, &[state.vm_state_raw()])?;
            window_txs.push(crate::sync::ncsp::window_codec::WindowTx {
                hash,
                height,
                vm_state: state.vm_state_raw(),
                unsigned: crate::sync::ncsp::window_codec::unsigned_bytes(tx)?,
            });
            hashes.push(hash);
        }
        // Section 5 encodes only unsigned header columns. The manifest retains
        // the complete cutoff and tip witnesses separately.
        block.header.witness = neo_protocol::payloads::Witness::empty();
        window_headers.push(block.header);
        window_hashes.push(hashes);
        Ok(())
    };
    push_anchor(0, genesis)?;
    for height in window_start..=opts.cutoff_height {
        let block = ledger
            .get_block(&cutoff_cache, HashOrIndex::Index(height))
            .map_err(|e| anyhow::anyhow!("read cutoff anchor block {height}: {e}"))?
            .with_context(|| format!("missing cutoff anchor block {height}"))?;
        push_anchor(height, block)?;
    }
    let (historical, stubs) = collect_compact_ledger(cutoff_snapshot.as_ref(), window_start)?;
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
        genesis_hash,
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

    // The tail is still being checked while frames are written. Keep the
    // previous package available until the entire replacement is durable.
    let parent = output_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (file, staged) = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("stage NCSP export in {}", parent.display()))?
        .into_parts();
    let written = (|| -> Result<u64> {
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
            let mut end = offset;
            let mut est_bytes = 64usize;
            while end < header_count && end - offset < WINDOW_FRAME_BLOCKS {
                let tx_count = window_hashes[end].len();
                let row_bytes = 64usize.saturating_add(tx_count.saturating_mul(32));
                if end > offset && est_bytes.saturating_add(row_bytes) > SECTION_FRAME_SOFT_BYTES {
                    break;
                }
                est_bytes = est_bytes.saturating_add(row_bytes);
                end += 1;
            }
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
        let mut tx_start = 0usize;
        while tx_start < window_txs.len() {
            let mut tx_end = tx_start;
            let mut est_bytes = 16usize;
            while tx_end < window_txs.len() && tx_end - tx_start < WINDOW_FRAME_BLOCKS {
                let rec_bytes = 48usize.saturating_add(window_txs[tx_end].unsigned.len());
                if tx_end > tx_start
                    && est_bytes.saturating_add(rec_bytes) > SECTION_FRAME_SOFT_BYTES
                {
                    break;
                }
                est_bytes = est_bytes.saturating_add(rec_bytes);
                tx_end += 1;
            }
            let raw =
                crate::sync::ncsp::window_codec::encode_window_txs(&window_txs[tx_start..tx_end])?;
            written += write_frame(
                &mut writer,
                TAG_SECTION5_ANCHOR_FRAME,
                ANCHOR_KIND_WINDOW_TX,
                &raw,
                opts.zstd_level,
            )?;
            tx_start = tx_end;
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
        for chunk in stubs.chunks(WINDOW_FRAME_BLOCKS) {
            let raw = crate::sync::ncsp::window_codec::encode_conflict_stubs(chunk)?;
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
        for height in (opts.cutoff_height..=opts.tip_height).skip(1) {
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
            // Use exact serialized block size and flush BEFORE exceeding the soft
            // frame limit so large-transaction blocks never overflow the 64 MiB cap.
            let exact_size = block.size().saturating_add(16);
            if !pending_blocks.is_empty()
                && pending_bytes.saturating_add(exact_size) >= V3_TAIL_FRAME_SOFT_BYTES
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
            pending_bytes = pending_bytes.saturating_add(exact_size);
            pending_blocks.push(block);
            if pending_blocks.len() >= V3_TAIL_FRAME_BLOCKS
                || pending_bytes >= V3_TAIL_FRAME_SOFT_BYTES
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
        writer.get_ref().sync_all().context("sync NCSP export")?;
        Ok(written)
    })()?;
    staged
        .persist(output_path)
        .with_context(|| format!("publish NCSP export at {}", output_path.display()))?;
    neo_primitives::durable_fs::sync_parent_directory(output_path)
        .context("sync NCSP directory after publishing the package")?;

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
