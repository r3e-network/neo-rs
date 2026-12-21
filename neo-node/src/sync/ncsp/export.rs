//! Streaming read-only `NCSP v1` exporter.

use super::format::{
    ANCIENT_FRAME_MAX_LOGICAL_BLOCKS, ANCIENT_FRAME_SOFT_BYTES, AncientRecord, EpochRootAnchor,
    FLAG_HAS_ANCIENT_SECTION, FLAG_HAS_TRACEABLE_SECTION, FLAG_HAS_ZK_PROOF, NcspManifest, TAG_EOF,
    TAG_SECTION2_FRAME, TAG_SECTION3_FRAME, TRACEABLE_FRAME_BLOCKS, TraceableFrameData,
    compress_payload, encode_ancient_records, sha256_prefix4, write_manifest,
};
use anyhow::{Context, Result, bail};
use neo_cryptography::Crypto;
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_execution::{LedgerContract, NeoToken, PolicyContract, TemporaryStorage};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::StorageKey;
use neo_storage::persistence::{SeekDirection, StoreCache, store::Store};
use neo_system::state_service::commit_handlers::{
    read_state_root_record, read_validated_state_root_record,
};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;
use tracing::info;

/// Options controlling `NCSP v1` package export.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExportNcspOptions {
    /// Inclusive starting height (`0` for genesis bootstrap packages).
    pub(crate) start: u32,
    /// Inclusive ending tip height.
    pub(crate) end: u32,
    /// Number of trailing blocks preserved as residual full-traceable headers
    /// (`None` defaults to `settings.max_traceable_blocks`).
    pub(crate) traceable_window: Option<u32>,
    /// Interval between embedded `EpochRootAnchor` checkpoints (`0` = tip only).
    pub(crate) epoch_interval: u32,
    /// Zstd compression level (`1..=22`, default `3`).
    pub(crate) zstd_level: i32,
}

/// Quantitative report emitted after exporting an `.ncsp` package.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExportNcspReport {
    pub(crate) start_height: u32,
    pub(crate) end_height: u32,
    pub(crate) traceable_window_start: u32,
    pub(crate) ancient_blocks: u64,
    pub(crate) ancient_empty_spans: u64,
    pub(crate) ancient_empty_blocks_folded: u64,
    pub(crate) ancient_tx_blocks: u64,
    pub(crate) traceable_blocks: u64,
    pub(crate) traceable_tx_blocks: u64,
    pub(crate) epoch_anchors: usize,
    pub(crate) bytes_written: u64,
    pub(crate) elapsed_secs: f64,
}

fn collect_split_heights(
    store: &dyn Store,
    cache: &StoreCache,
    settings: &ProtocolSettings,
    start: u32,
    end: u32,
    epoch_heights: &BTreeSet<u32>,
) -> BTreeSet<u32> {
    let mut splits = BTreeSet::new();
    for hf in Hardfork::ALL {
        if let Some(&h) = settings.hardforks.get(&hf)
            && h > start
            && h <= end
        {
            splits.insert(h);
        }
    }
    let policy_prefix = StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_HARDFORK);
    for (k, item) in store.find(Some(&policy_prefix), SeekDirection::Forward) {
        if k.id != PolicyContract::ID {
            break;
        }
        let suffix = k.suffix();
        if suffix.first().copied() != Some(PolicyContract::PREFIX_HARDFORK) {
            break;
        }
        let bytes = item.value_bytes();
        if let Some(h) = decode_signed_le_u32(bytes.as_ref())
            && h > start
            && h <= end
        {
            splits.insert(h);
        }
    }

    // NeoToken::PREFIX_GAS_PER_BLOCK = 29; record index `r` becomes active at block `r - 1`.
    let gas_prefix = StorageKey::create(NeoToken::ID, 29);
    for (k, _) in store.find(Some(&gas_prefix), SeekDirection::Forward) {
        if k.id != NeoToken::ID {
            break;
        }
        let suffix = k.suffix();
        if suffix.first().copied() == Some(29) && suffix.len() >= 5 {
            let rec_idx = u32::from_be_bytes([
                suffix[suffix.len() - 4],
                suffix[suffix.len() - 3],
                suffix[suffix.len() - 2],
                suffix[suffix.len() - 1],
            ]);
            let eff = rec_idx.saturating_sub(1);
            if eff > start && eff <= end {
                splits.insert(eff);
            }
        }
    }
    let _ = cache;
    let _ = epoch_heights;
    splits
}

fn decode_signed_le_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return Some(0);
    }
    if bytes.last().is_some_and(|b| b & 0x80 != 0) {
        return None;
    }
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == 0 {
        end -= 1;
    }
    if end > 4 {
        return None;
    }
    let mut buf = [0u8; 4];
    buf[..end].copy_from_slice(&bytes[..end]);
    Some(u32::from_le_bytes(buf))
}

fn read_anchor(cache: &StoreCache, height: u32) -> Result<Option<EpochRootAnchor>> {
    if let Some(validated) =
        read_validated_state_root_record(cache, height).map_err(anyhow::Error::msg)?
    {
        return Ok(Some(EpochRootAnchor {
            height,
            root_hash: validated.root_hash,
            witness: validated.witness,
        }));
    }
    if let Some(local) = read_state_root_record(cache, height).map_err(anyhow::Error::msg)? {
        return Ok(Some(EpochRootAnchor {
            height,
            root_hash: local.root_hash,
            witness: local.witness,
        }));
    }
    Ok(None)
}

fn flush_section2_frame(
    writer: &mut BufWriter<File>,
    records: &mut Vec<AncientRecord>,
    first_height: u32,
    last_height: u32,
    zstd_level: i32,
) -> Result<u64> {
    if records.is_empty() {
        return Ok(0);
    }
    let raw = encode_ancient_records(records)?;
    records.clear();
    let compressed = compress_payload(&raw, zstd_level)?;
    let tag = sha256_prefix4(&compressed);
    writer.write_all(&[TAG_SECTION2_FRAME])?;
    writer.write_all(&first_height.to_le_bytes())?;
    writer.write_all(&last_height.to_le_bytes())?;
    writer.write_all(&(raw.len() as u32).to_le_bytes())?;
    writer.write_all(&(compressed.len() as u32).to_le_bytes())?;
    writer.write_all(&tag)?;
    writer.write_all(&compressed)?;
    Ok((1 + 16 + 4 + compressed.len()) as u64)
}

fn write_section3_frame(
    writer: &mut BufWriter<File>,
    frame: &TraceableFrameData,
    zstd_level: i32,
) -> Result<u64> {
    let raw_cols = frame.encode_columns()?;
    let compressed_cols = compress_payload(&raw_cols, zstd_level)?;

    let mut raw_nonces_bytes = Vec::with_capacity(frame.raw_nonces.len() * 8);
    for &nonce in &frame.raw_nonces {
        raw_nonces_bytes.extend_from_slice(&nonce.to_le_bytes());
    }

    // Bind both raw incompressible nonces and compressed columns with a full SHA-256 digest.
    let mut hash_input = Vec::with_capacity(raw_nonces_bytes.len() + compressed_cols.len());
    hash_input.extend_from_slice(&raw_nonces_bytes);
    hash_input.extend_from_slice(&compressed_cols);
    let digest = Crypto::sha256(&hash_input);

    writer.write_all(&[TAG_SECTION3_FRAME])?;
    writer.write_all(&frame.frame_start_height.to_le_bytes())?;
    writer.write_all(&frame.frame_block_count.to_le_bytes())?;
    writer.write_all(&digest)?;
    writer.write_all(&raw_nonces_bytes)?;
    writer.write_all(&(raw_cols.len() as u32).to_le_bytes())?;
    writer.write_all(&(compressed_cols.len() as u32).to_le_bytes())?;
    writer.write_all(&compressed_cols)?;

    Ok((1 + 8 + 32 + raw_nonces_bytes.len() + 8 + compressed_cols.len()) as u64)
}

/// Exports `opts.start..=opts.end` from `store` (read-only) into an `NCSP v1` `.ncsp` file.
pub(crate) fn export_ncsp_range(
    store: &dyn Store,
    settings: &ProtocolSettings,
    opts: ExportNcspOptions,
    output_path: &Path,
) -> Result<ExportNcspReport> {
    let started = Instant::now();
    let start = opts.start;
    let end = opts.end;
    if start > end {
        bail!("export-ncsp invalid range: start ({start}) > end ({end})");
    }
    let validators_count = usize::try_from(settings.validators_count.max(1)).unwrap_or(7) as u8;
    let traceable_window = opts
        .traceable_window
        .unwrap_or(settings.max_traceable_blocks)
        .max(1);
    let raw_window_start = end.saturating_add(1).saturating_sub(traceable_window);
    let traceable_window_start = raw_window_start.max(start.max(1));

    let snapshot = store.snapshot();
    let cache = StoreCache::new_from_snapshot(snapshot);
    let ledger = LedgerContract::new();

    let genesis = ledger
        .get_block(&cache, HashOrIndex::Index(0))
        .with_context(|| "read genesis block for export-ncsp")?
        .context("missing genesis block (height 0) in store")?;
    let genesis_hash = genesis.hash();
    let start_prev_hash = if start == 0 {
        UInt256::zero()
    } else {
        ledger
            .get_block_hash_by_index(&cache, start - 1)
            .with_context(|| format!("read parent hash at {}", start - 1))?
            .with_context(|| format!("missing parent block hash at {}", start - 1))?
    };
    let tip_block = ledger
        .get_block(&cache, HashOrIndex::Index(end))
        .with_context(|| format!("read tip block {end}"))?
        .with_context(|| format!("missing tip block {end} in store"))?;
    let tip_header = tip_block.header.clone();

    let window_prev_hash = if traceable_window_start <= end {
        if traceable_window_start == 1 {
            genesis_hash
        } else {
            ledger
                .get_block_hash_by_index(&cache, traceable_window_start - 1)
                .with_context(|| {
                    format!("read window_prev_hash at {}", traceable_window_start - 1)
                })?
                .with_context(|| {
                    format!("missing window_prev_hash at {}", traceable_window_start - 1)
                })?
        }
    } else {
        UInt256::zero()
    };

    // Collect StateRoot epoch anchors (every `epoch_interval`, at window boundary, and at tip).
    let mut epoch_height_set = BTreeSet::new();
    if opts.epoch_interval > 0 {
        let rem = start % opts.epoch_interval;
        let mut h = if rem == 0 {
            start
        } else {
            start.saturating_add(opts.epoch_interval - rem)
        };
        while h < end {
            epoch_height_set.insert(h);
            match h.checked_add(opts.epoch_interval) {
                Some(next) => h = next,
                None => break,
            }
        }
    }
    if traceable_window_start > start && traceable_window_start <= end {
        epoch_height_set.insert(traceable_window_start - 1);
    }
    epoch_height_set.insert(end);

    let mut epoch_roots = Vec::with_capacity(epoch_height_set.len());
    let mut epoch_anchor_heights = BTreeSet::new();
    for &h in &epoch_height_set {
        if let Some(anchor) = read_anchor(&cache, h)? {
            epoch_anchor_heights.insert(h);
            epoch_roots.push(anchor);
        }
    }

    let forced_block_splits =
        collect_split_heights(store, &cache, settings, start, end, &epoch_anchor_heights);
    let has_temp_storage = TemporaryStorage::has_any_valid_till_entries(&cache);
    let huyao_height = settings.hardforks.get(&Hardfork::HfHuyao).copied();

    let has_ancient = start < traceable_window_start;
    let has_traceable = traceable_window_start <= end;
    let mut flags = 0u8;
    if has_ancient {
        flags |= FLAG_HAS_ANCIENT_SECTION;
    }
    if has_traceable {
        flags |= FLAG_HAS_TRACEABLE_SECTION;
    }
    let zk_empty_chain_proof: Option<Vec<u8>> = None;
    if zk_empty_chain_proof.is_some() {
        flags |= FLAG_HAS_ZK_PROOF;
    }

    let manifest = NcspManifest {
        network_magic: settings.network,
        genesis_hash,
        start_height: start,
        start_prev_hash,
        tip_height: end,
        traceable_window_start,
        window_prev_hash,
        tip_header,
        epoch_roots,
        referenced_empty_headers: Vec::new(),
        zk_empty_chain_proof,
    };

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create export parent dir {}", parent.display()))?;
    }
    let file = File::create(output_path)
        .with_context(|| format!("create export file {}", output_path.display()))?;
    let res = (|| -> Result<ExportNcspReport> {
        let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);
        let mut bytes_written = write_manifest(&mut writer, &manifest, flags, opts.zstd_level)?;

        let mut ancient_blocks = 0u64;
        let mut ancient_empty_spans = 0u64;
        let mut ancient_empty_blocks_folded = 0u64;
        let mut ancient_tx_blocks = 0u64;
        let mut traceable_blocks = 0u64;
        let mut traceable_tx_blocks = 0u64;

        // === Section 2: Ancient zero-empty-block stream ===
        if has_ancient {
            let ancient_end = traceable_window_start - 1;
            let mut frame_records: Vec<AncientRecord> = Vec::with_capacity(4096);
            let mut frame_first = start;
            let mut frame_last = start;
            let mut frame_approx_bytes = 0usize;
            let mut frame_logical_blocks = 0u32;

            let mut open_span: Option<(u32, u32, u64, UInt256)> = None;

            let close_span = |open: &mut Option<(u32, u32, u64, UInt256)>,
                              with_hash: bool,
                              recs: &mut Vec<AncientRecord>,
                              spans: &mut u64,
                              folded: &mut u64| {
                if let Some((s_start, s_count, s_ts, s_hash)) = open.take() {
                    *spans += 1;
                    *folded += u64::from(s_count);
                    if with_hash {
                        recs.push(AncientRecord::EmptySpanWithHash {
                            start_index: s_start,
                            count: s_count,
                            end_timestamp_ms: s_ts,
                            end_block_hash: s_hash,
                        });
                    } else {
                        recs.push(AncientRecord::EmptySpan {
                            start_index: s_start,
                            count: s_count,
                            end_timestamp_ms: s_ts,
                        });
                    }
                }
            };

            let mut h = start;
            while h <= ancient_end {
                let block = ledger
                    .get_block(&cache, HashOrIndex::Index(h))
                    .with_context(|| format!("read ancient block {h}"))?
                    .with_context(|| format!("missing ancient block {h}"))?;
                let block_hash = block.hash();
                ancient_blocks += 1;

                let is_temp_sensitive = has_temp_storage && huyao_height.is_some_and(|hh| h >= hh);
                let must_emit_full_block = h == 0
                    || !block.transactions.is_empty()
                    || forced_block_splits.contains(&h)
                    || is_temp_sensitive;
                let is_epoch_boundary = epoch_anchor_heights.contains(&h);

                if must_emit_full_block {
                    // Close any open empty span with implicit hash (this block's previous_hash IS it!).
                    close_span(
                        &mut open_span,
                        false,
                        &mut frame_records,
                        &mut ancient_empty_spans,
                        &mut ancient_empty_blocks_folded,
                    );
                    if h == 0 {
                        let est = 512 + block.transactions.len() * 256;
                        frame_records.push(AncientRecord::GenesisBlock(block));
                        frame_approx_bytes += est;
                    } else {
                        let est = 128 + block.transactions.len() * 256;
                        ancient_tx_blocks += 1;
                        frame_records.push(AncientRecord::UnsignedTxBlock {
                            unsigned_header: block.header.to_unsigned(),
                            transactions: block.transactions,
                        });
                        frame_approx_bytes += est;
                    }
                } else {
                    match &mut open_span {
                        Some((_, count, end_ts, end_hash)) => {
                            *count += 1;
                            *end_ts = block.header.timestamp();
                            *end_hash = block_hash;
                        }
                        None => {
                            open_span = Some((h, 1, block.header.timestamp(), block_hash));
                        }
                    }
                    // If this empty block is an epoch StateRoot anchor, close it explicitly
                    // with its hash so the importer verifies StateRoot(h) right at `h` even if
                    // block `h + 1` is also empty.
                    if is_epoch_boundary && h < ancient_end {
                        close_span(
                            &mut open_span,
                            true,
                            &mut frame_records,
                            &mut ancient_empty_spans,
                            &mut ancient_empty_blocks_folded,
                        );
                    }
                }

                frame_last = h;
                frame_logical_blocks += 1;

                let should_flush = open_span.is_none()
                    && (frame_logical_blocks >= ANCIENT_FRAME_MAX_LOGICAL_BLOCKS
                        || frame_approx_bytes >= ANCIENT_FRAME_SOFT_BYTES);
                if should_flush && !frame_records.is_empty() {
                    bytes_written += flush_section2_frame(
                        &mut writer,
                        &mut frame_records,
                        frame_first,
                        frame_last,
                        opts.zstd_level,
                    )?;
                    frame_first = h.saturating_add(1);
                    frame_approx_bytes = 0;
                    frame_logical_blocks = 0;
                }

                if h > 0 && h.is_multiple_of(500_000) {
                    info!(
                        target: "neo::ncsp",
                        height = h,
                        end,
                        folded_empty = ancient_empty_blocks_folded,
                        tx_blocks = ancient_tx_blocks,
                        elapsed_secs = format_args!("{:.1}", started.elapsed().as_secs_f64()),
                        "export-ncsp progress (section 2 ancient)"
                    );
                }
                if h == ancient_end {
                    break;
                }
                h += 1;
            }

            // Close trailing span at `ancient_end`: implicit hash comes from `manifest.window_prev_hash`
            // (when Section 3 follows) or `manifest.tip_header.hash()` (when Section 2 reaches tip).
            close_span(
                &mut open_span,
                false,
                &mut frame_records,
                &mut ancient_empty_spans,
                &mut ancient_empty_blocks_folded,
            );
            bytes_written += flush_section2_frame(
                &mut writer,
                &mut frame_records,
                frame_first,
                frame_last,
                opts.zstd_level,
            )?;
        }

        // === Section 3: Traceable columnar residual self-verifying chain ===
        if has_traceable {
            let mut h = traceable_window_start;
            while h <= end {
                let remaining = end - h + 1;
                let frame_count = remaining.min(TRACEABLE_FRAME_BLOCKS);
                let frame_end = h + frame_count - 1;

                let mut first_timestamp = 0u64;
                let mut prev_timestamp = 0u64;
                let mut prev_primary = 0u8;
                let mut bitmap = vec![0u8; (frame_count as usize).div_ceil(8)];
                let mut versions_rle: Vec<(u32, u32)> = Vec::new();
                let mut delta_timestamps: Vec<i64> =
                    Vec::with_capacity((frame_count as usize).saturating_sub(1));
                let mut delta_primary_indices: Vec<u8> = Vec::with_capacity(frame_count as usize);
                let mut next_consensus_rle: Vec<(u32, UInt160)> = Vec::new();
                let mut raw_nonces: Vec<u64> = Vec::with_capacity(frame_count as usize);
                let mut tx_lists: Vec<Vec<neo_protocol::payloads::Transaction>> = Vec::new();

                for idx in 0..frame_count {
                    let height = h + idx;
                    let block = ledger
                        .get_block(&cache, HashOrIndex::Index(height))
                        .with_context(|| format!("read traceable block {height}"))?
                        .with_context(|| format!("missing traceable block {height}"))?;
                    traceable_blocks += 1;
                    let header = &block.header;

                    if idx == 0 {
                        first_timestamp = header.timestamp();
                        delta_primary_indices.push(header.primary_index());
                    } else {
                        let dt = (header.timestamp() as i128) - (prev_timestamp as i128);
                        let dt_i64 = i64::try_from(dt).context("timestamp delta overflows i64")?;
                        delta_timestamps.push(dt_i64);
                        let expected_p = (prev_primary + 1) % validators_count;
                        let dp = (header.primary_index() + validators_count - expected_p)
                            % validators_count;
                        delta_primary_indices.push(dp);
                    }
                    prev_timestamp = header.timestamp();
                    prev_primary = header.primary_index();
                    raw_nonces.push(header.nonce());

                    let ver = header.version();
                    if let Some((run, last_v)) = versions_rle.last_mut()
                        && *last_v == ver
                    {
                        *run += 1;
                    } else {
                        versions_rle.push((1, ver));
                    }

                    let nc = *header.next_consensus();
                    if let Some((run, last_nc)) = next_consensus_rle.last_mut()
                        && *last_nc == nc
                    {
                        *run += 1;
                    } else {
                        next_consensus_rle.push((1, nc));
                    }

                    if !block.transactions.is_empty() {
                        traceable_tx_blocks += 1;
                        let i = idx as usize;
                        bitmap[i / 8] |= 1 << (i & 7);
                        tx_lists.push(block.transactions);
                    }
                }

                let frame = TraceableFrameData {
                    frame_start_height: h,
                    frame_block_count: frame_count,
                    first_timestamp,
                    non_empty_bitmap: bitmap,
                    versions_rle,
                    delta_timestamps,
                    delta_primary_indices,
                    next_consensus_rle,
                    raw_nonces,
                    tx_lists,
                };
                bytes_written += write_section3_frame(&mut writer, &frame, opts.zstd_level)?;

                if frame_end == end {
                    break;
                }
                h = frame_end + 1;
            }
        }

        writer.write_all(&[TAG_EOF])?;
        bytes_written += 1;
        writer.flush()?;

        Ok(ExportNcspReport {
            start_height: start,
            end_height: end,
            traceable_window_start,
            ancient_blocks,
            ancient_empty_spans,
            ancient_empty_blocks_folded,
            ancient_tx_blocks,
            traceable_blocks,
            traceable_tx_blocks,
            epoch_anchors: manifest.epoch_roots.len(),
            bytes_written,
            elapsed_secs: started.elapsed().as_secs_f64(),
        })
    })();

    if res.is_err() {
        let _ = std::fs::remove_file(output_path);
    }
    res
}
