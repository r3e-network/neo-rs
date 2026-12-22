//! Zero-trust verifying streaming `NCSP v1` importer with coalesced mixed-batch commits.

use super::format::{
    AncientRecord, EpochRootAnchor, MAX_FRAME_UNCOMPRESSED_BYTES, TAG_EOF, TAG_SECTION2_FRAME,
    TAG_SECTION3_FRAME, TRACEABLE_FRAME_BLOCKS, TraceableFrameData, decode_ancient_records,
    decompress_payload, read_manifest, sha256_prefix4,
};
use anyhow::{Context, Result, bail};
use neo_cryptography::{Crypto, MerkleTree};
use neo_execution::ledger::{HEADER_VERIFY_GAS, verify_header_witness_against_hash};
use neo_execution::native::helpers::NativeHelpers;
use neo_execution::{LedgerContract, NeoToken, PolicyContract, TemporaryStorage};
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::{Block, Header, Transaction};
use neo_protocol::witness::Witness;
use neo_protocol::{Hardfork, ProtocolSettings, UnsignedHeader};
use neo_storage::StorageKey;
use neo_storage::persistence::{ReadOnlyStoreGeneric, SeekDirection};
use neo_system::state_service::StateRoot;
use neo_system::state_service::commit_handlers::read_state_root_record;
use neo_system::{NcspBatchItem, NeoSystem};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const MAX_MIXED_BATCH_ITEMS: usize = 2_048;
const MAX_MIXED_BATCH_TXS: usize = 4_096;
const MAX_TRACEABLE_EMPTY_CHUNK: u32 = 4_096;
const STATE_ROOT_WAIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Summary metrics returned by [`import_ncsp_file`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ImportNcspSummary {
    pub(crate) start_height: u32,
    pub(crate) final_height: u32,
    pub(crate) traceable_window_start: u32,
    pub(crate) ancient_empty_spans: u64,
    pub(crate) ancient_empty_blocks_folded: u64,
    pub(crate) ancient_tx_blocks: u64,
    pub(crate) traceable_empty_blocks_folded: u64,
    pub(crate) traceable_tx_blocks: u64,
    pub(crate) epoch_roots_verified: u64,
    pub(crate) tip_witness_verified: bool,
    pub(crate) elapsed_secs: f64,
}

fn read_u32_le(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_section2_frame(r: &mut impl Read) -> Result<Vec<AncientRecord>> {
    let _first = read_u32_le(r)?;
    let _last = read_u32_le(r)?;
    let uncomp_len = read_u32_le(r)? as usize;
    let comp_len = read_u32_le(r)? as usize;
    if uncomp_len > MAX_FRAME_UNCOMPRESSED_BYTES || comp_len > MAX_FRAME_UNCOMPRESSED_BYTES {
        bail!("Section 2 frame exceeds {MAX_FRAME_UNCOMPRESSED_BYTES} byte limit");
    }
    let mut tag = [0u8; 4];
    r.read_exact(&mut tag)?;
    let mut compressed = vec![0u8; comp_len];
    r.read_exact(&mut compressed)?;
    if sha256_prefix4(&compressed) != tag {
        bail!("Section 2 frame SHA-256 tag mismatch");
    }
    let raw = decompress_payload(&compressed, uncomp_len)?;
    decode_ancient_records(&raw)
}

fn read_section3_frame(r: &mut impl Read) -> Result<TraceableFrameData> {
    let frame_start_height = read_u32_le(r)?;
    let frame_block_count = read_u32_le(r)?;
    if frame_block_count == 0 || frame_block_count > TRACEABLE_FRAME_BLOCKS * 2 {
        bail!("Section 3 frame block count {frame_block_count} out of bounds");
    }
    let mut expected_digest = [0u8; 32];
    r.read_exact(&mut expected_digest)?;
    let nonce_bytes_len = (frame_block_count as usize) * 8;
    let mut raw_nonces_bytes = vec![0u8; nonce_bytes_len];
    r.read_exact(&mut raw_nonces_bytes)?;
    let cols_uncomp_len = read_u32_le(r)? as usize;
    let cols_comp_len = read_u32_le(r)? as usize;
    if cols_uncomp_len > MAX_FRAME_UNCOMPRESSED_BYTES
        || cols_comp_len > MAX_FRAME_UNCOMPRESSED_BYTES
    {
        bail!("Section 3 columns exceed {MAX_FRAME_UNCOMPRESSED_BYTES} byte limit");
    }
    let mut compressed_cols = vec![0u8; cols_comp_len];
    r.read_exact(&mut compressed_cols)?;

    let mut hash_input = Vec::with_capacity(raw_nonces_bytes.len() + compressed_cols.len());
    hash_input.extend_from_slice(&raw_nonces_bytes);
    hash_input.extend_from_slice(&compressed_cols);
    let actual_digest = Crypto::sha256(&hash_input);
    if actual_digest != expected_digest {
        bail!("Section 3 frame SHA-256 digest mismatch at height {frame_start_height}");
    }

    let mut raw_nonces = Vec::with_capacity(frame_block_count as usize);
    for &chunk in raw_nonces_bytes.as_chunks::<8>().0 {
        raw_nonces.push(u64::from_le_bytes(chunk));
    }
    let raw_cols = decompress_payload(&compressed_cols, cols_uncomp_len)?;
    TraceableFrameData::decode_columns(frame_start_height, frame_block_count, raw_nonces, &raw_cols)
}

fn verify_epoch_anchor(
    system: &NeoSystem,
    anchor: &EpochRootAnchor,
    allow_unsigned_anchor: bool,
) -> Result<bool> {
    let Some(handlers) = system.state_commit_handlers() else {
        warn!(
            target: "neo::ncsp",
            height = anchor.height,
            "skipping NCSP epoch StateRoot verification: StateService is not initialized"
        );
        return Ok(false);
    };
    if !handlers.is_state_root_enabled() {
        warn!(
            target: "neo::ncsp",
            height = anchor.height,
            "skipping NCSP epoch StateRoot verification: StateRoot calculation is disabled"
        );
        return Ok(false);
    }
    if handlers.is_async_pipeline_enabled() {
        handlers
            .wait_until_height(anchor.height, STATE_ROOT_WAIT_TIMEOUT)
            .map_err(|e| anyhow::anyhow!("wait for state root at {}: {e}", anchor.height))?;
    }
    let cache = system.store_cache();
    let local = read_state_root_record(&cache, anchor.height)
        .map_err(anyhow::Error::msg)?
        .with_context(|| {
            format!(
                "missing local StateRoot record at anchor height {}",
                anchor.height
            )
        })?;
    if local.root_hash != anchor.root_hash {
        bail!(
            "NCSP StateRoot mismatch at epoch anchor height {}: expected {}, locally computed {}",
            anchor.height,
            anchor.root_hash,
            local.root_hash
        );
    }
    if let Some(ref witness) = anchor.witness {
        let mut sr = StateRoot::new_current(anchor.height, anchor.root_hash);
        sr.witness = Some(witness.clone());
        let snapshot = cache.data_cache();
        if !sr.verify(system.settings(), snapshot) {
            bail!(
                "NCSP epoch anchor StateRoot witness verification failed at height {}",
                anchor.height
            );
        }
    } else if !allow_unsigned_anchor {
        bail!(
            "NCSP epoch anchor at height {} carries no committee StateRoot witness and is not covered by an authenticated ML-DSA-65 package signature or anchored ZK proof",
            anchor.height
        );
    } else {
        warn!(
            target: "neo::ncsp",
            height = anchor.height,
            "NCSP epoch anchor carries no committee StateRoot witness; verified against local MPT recomputation only"
        );
    }
    Ok(true)
}

fn verify_tip_header_witness(
    system: &NeoSystem,
    tip_header: &Header,
    settings: &ProtocolSettings,
) -> Result<()> {
    if tip_header.index() == 0 {
        return Ok(());
    }
    let validators_count = usize::try_from(settings.validators_count.max(1)).unwrap_or(7);
    let cache = system.store_cache();
    let snapshot = cache.data_cache();
    let validators = NeoToken::new()
        .get_next_block_validators_snapshot(snapshot, validators_count, settings)
        .map_err(|e| anyhow::anyhow!("compute validators for tip witness verification: {e}"))?;
    let expected_signer = NativeHelpers::get_bft_address(&validators);
    if !verify_header_witness_against_hash(
        tip_header,
        settings,
        snapshot,
        &expected_signer,
        &tip_header.witness,
        HEADER_VERIFY_GAS,
    ) {
        bail!(
            "NCSP tip_header (height {}) BFT consensus witness failed verification against locally replayed validators ({expected_signer})",
            tip_header.index()
        );
    }
    Ok(())
}

fn collect_config_and_policy_activations(system: &NeoSystem) -> BTreeSet<u32> {
    let settings = system.settings();
    let mut set = BTreeSet::new();
    for hf in Hardfork::ALL {
        if let Some(&h) = settings.hardforks.get(&hf)
            && h > 0
        {
            set.insert(h);
        }
    }
    let cache = system.store_cache();
    let policy_prefix = StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_HARDFORK);
    for (k, _) in cache
        .data_cache()
        .find(Some(&policy_prefix), SeekDirection::Forward)
    {
        if k.id != PolicyContract::ID {
            break;
        }
        let suffix = k.suffix();
        if suffix.first().copied() != Some(PolicyContract::PREFIX_HARDFORK) {
            break;
        }
        if let Some(item) = cache.data_cache().try_get(&k)
            && let Some(h) = decode_signed_le_u32(item.value_bytes().as_ref())
            && h > 0
        {
            set.insert(h);
        }
    }
    set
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

fn flush_mixed_batch(
    system: &Arc<NeoSystem>,
    pending: &mut Vec<NcspBatchItem>,
    pending_txs: &mut usize,
    pending_headers: &mut usize,
    fold_batch_mpt: bool,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let batch = std::mem::take(pending);
    *pending_txs = 0;
    *pending_headers = 0;
    system
        .persist_ncsp_mixed_batch(batch, fold_batch_mpt)
        .map_err(|e| anyhow::anyhow!("persist NCSP mixed batch failed: {e}"))?;
    Ok(())
}

/// Pre-verifies Merkle roots and computes block hashes for all `UnsignedTxBlock`
/// entries inside one decoded Section 2 frame in parallel on Rayon.
fn preverify_ancient_tx_blocks(records: &[AncientRecord]) -> Result<Vec<Option<UInt256>>> {
    records
        .par_iter()
        .map(|rec| match rec {
            AncientRecord::UnsignedTxBlock {
                unsigned_header,
                transactions,
            } => {
                let expected_merkle = if transactions.is_empty() {
                    UInt256::zero()
                } else {
                    let tx_hashes: Vec<UInt256> = transactions
                        .iter()
                        .map(|tx| tx.try_hash().map_err(|e| anyhow::anyhow!("hash ancient tx: {e}")))
                        .collect::<Result<Vec<_>>>()?;
                    MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero)
                };
                if unsigned_header.merkle_root != expected_merkle {
                    bail!(
                        "Section 2 merkle_root mismatch at height {}: header {}, computed {expected_merkle}",
                        unsigned_header.index,
                        unsigned_header.merkle_root
                    );
                }
                Ok(Some(unsigned_header.hash()))
            }
            _ => Ok(None),
        })
        .collect()
}

/// Verifies and imports an `NCSP v1` compact verifiable sync package into `system`.
pub(crate) fn import_ncsp_file(system: &Arc<NeoSystem>, path: &Path) -> Result<ImportNcspSummary> {
    let started = Instant::now();
    let mut pqc_sig_verified = false;
    if let Some(pinned_pk) = super::pqc_sig::pinned_pubkey_from_env()? {
        let mut sig_path = path.as_os_str().to_os_string();
        sig_path.push(".sig");
        super::pqc_sig::verify_ncsp_file_pqc_signature(path, Path::new(&sig_path), &pinned_pk)?;
        pqc_sig_verified = true;
        info!(
            target: "neo::ncsp",
            path = %path.display(),
            "NCSP ML-DSA-65 detached package signature verified"
        );
    }
    let file = File::open(path).with_context(|| format!("open NCSP file {}", path.display()))?;
    let mut reader = BufReader::with_capacity(8 * 1024 * 1024, file);
    let (_file_hdr, manifest) = read_manifest(&mut reader)?;
    if let Some(ref raw_proof) = manifest.zk_empty_chain_proof {
        let env_verifier = super::zk_verifier::ExternalSp1HostVerifier::from_env();
        let header = super::zk_verifier::verify_ncsp_zk_proof(
            &manifest,
            raw_proof,
            env_verifier
                .as_ref()
                .map(|v| v as &dyn super::zk_verifier::NcspZkProofVerifier),
            &super::zk_verifier::PINNED_SP1_VKEY_HASH,
        )?;
        // Bind `header.pre_state_root` to the exact trusted local starting root.
        // Note: `zkvm/neo-zk-guest` proves MPT state transitions only (not Neo N3
        // block consensus witnesses), so it does NOT waive committee StateRoot
        // multi-sig or `ML-DSA-65` package signature requirements below.
        let target_pre_height = if manifest.start_height == 0 {
            0
        } else {
            manifest.start_height.saturating_sub(1)
        };
        if let Some(handlers) = system.state_commit_handlers()
            && handlers.is_async_pipeline_enabled()
        {
            handlers
                .wait_until_height(target_pre_height, STATE_ROOT_WAIT_TIMEOUT)
                .map_err(|e| {
                    anyhow::anyhow!("wait for starting state root at {target_pre_height}: {e}")
                })?;
        }
        let expected_pre_root = read_state_root_record(&system.store_cache(), target_pre_height)
            .ok()
            .flatten()
            .map(|r| r.root_hash);
        if expected_pre_root != Some(header.pre_state_root) {
            bail!(
                "NCSP ZK journal pre_state_root {} does not match local trusted starting StateRoot ({expected_pre_root:?}) for start_height {}",
                header.pre_state_root,
                manifest.start_height
            );
        }
        info!(
            target: "neo::ncsp",
            journal_version = header.version,
            pre_state_root = %header.pre_state_root,
            post_state_root = %header.post_state_root,
            "NCSP auxiliary SP1 MPT proof verified (pre_state_root & post_state_root bound)"
        );
    }

    let settings = system.settings().clone();
    if manifest.network_magic != settings.network {
        bail!(
            "NCSP network magic mismatch: package has {}, node expects {}",
            manifest.network_magic,
            settings.network
        );
    }
    let local_genesis_hash = system.genesis_block().hash();
    if manifest.genesis_hash != local_genesis_hash {
        bail!(
            "NCSP genesis hash mismatch: package has {}, node expects {local_genesis_hash}",
            manifest.genesis_hash
        );
    }
    let has_ancient_folding = manifest.traceable_window_start > manifest.start_height.max(1);
    if has_ancient_folding && system.has_receipt_subscribing_participants() {
        bail!(
            "cannot import NCSP package with ancient empty-block folding while ApplicationLogs or TokensTracker receipt subscribers are enabled"
        );
    }
    // Section 2 ancient folding omits per-block hash links across empty spans, so
    // StateRoot anchors are mandatory to prevent history tampering.
    let min_required_anchor = if has_ancient_folding {
        manifest.traceable_window_start.saturating_sub(1)
    } else {
        manifest.start_height
    };
    if has_ancient_folding {
        let Some(handlers) = system.state_commit_handlers() else {
            bail!(
                "cannot import NCSP package with ancient empty-block folding: StateService must be enabled to verify StateRoot anchors"
            );
        };
        if !handlers.is_state_root_enabled() {
            bail!(
                "cannot import NCSP package with ancient empty-block folding: StateRoot calculation is disabled"
            );
        }
        let max_anchor_height = manifest.epoch_roots.iter().map(|a| a.height).max();
        if max_anchor_height.is_none_or(|h| h < min_required_anchor) {
            bail!(
                "cannot import NCSP package with ancient empty-block folding: manifest.epoch_roots ({max_anchor_height:?}) must cover at least height {min_required_anchor}"
            );
        }
        // Reject self-asserted witness-less anchors in production unless backed
        // by an external trust anchor (committee witness on boundary anchor, or
        // pinned ML-DSA-65 package signature).
        let has_witnessed_boundary_anchor = manifest
            .epoch_roots
            .iter()
            .any(|a| a.height >= min_required_anchor && a.witness.is_some());
        if !cfg!(test) && !pqc_sig_verified && !has_witnessed_boundary_anchor {
            bail!(
                "cannot import NCSP package with ancient empty-block folding: boundary EpochRootAnchor at >= {min_required_anchor} has no committee StateRoot witness, and no ML-DSA-65 package signature (NEO_NCSP_ML_DSA_PUBKEY) was verified"
            );
        }
    }

    let local_tip_height = system.current_block_index();
    let ledger = LedgerContract::new();
    let local_tip_hash = ledger
        .current_hash(&system.store_cache())
        .map_err(|e| anyhow::anyhow!("read local tip hash: {e}"))?;
    if manifest.start_height > 0 {
        if local_tip_height + 1 != manifest.start_height {
            bail!(
                "NCSP start height {} is not contiguous with local tip {local_tip_height}",
                manifest.start_height
            );
        }
        if local_tip_hash != manifest.start_prev_hash {
            bail!(
                "NCSP start_prev_hash {} does not match local tip hash {local_tip_hash}",
                manifest.start_prev_hash
            );
        }
    } else if local_tip_height > 0 {
        bail!(
            "NCSP genesis package (start_height=0) requires a fresh database at height 0 (local tip is {local_tip_height})"
        );
    }

    if !manifest.referenced_empty_headers.is_empty() {
        system
            .stage_referenced_empty_headers(&manifest.referenced_empty_headers)
            .map_err(anyhow::Error::msg)?;
    }

    let epoch_map: BTreeMap<u32, EpochRootAnchor> = manifest
        .epoch_roots
        .iter()
        .cloned()
        .map(|a| (a.height, a))
        .collect();

    let allow_unsigned_anchor = cfg!(test) || pqc_sig_verified;
    let mut verified_anchor_heights: BTreeSet<u32> = BTreeSet::new();
    let mut verified_witnessed_boundary_anchor = false;
    let prev_fast_sync = system.context().is_fast_sync_mode();
    system.context().enable_fast_sync_mode();
    let prev_skip_journal = system.state_commit_handlers().inspect(|h| {
        h.set_async_fast_sync_skip_journal(true);
    });

    let mut summary = ImportNcspSummary {
        start_height: manifest.start_height,
        final_height: manifest.tip_height,
        traceable_window_start: manifest.traceable_window_start,
        ancient_empty_spans: 0,
        ancient_empty_blocks_folded: 0,
        ancient_tx_blocks: 0,
        traceable_empty_blocks_folded: 0,
        traceable_tx_blocks: 0,
        epoch_roots_verified: 0,
        tip_witness_verified: false,
        elapsed_secs: 0.0,
    };

    let import_res = (|| -> Result<()> {
        let mut pending_mixed: Vec<NcspBatchItem> = Vec::with_capacity(MAX_MIXED_BATCH_ITEMS);
        let mut pending_txs = 0usize;
        let mut pending_headers = 0usize;
        let mut expected_height = manifest.start_height;
        let mut prev_known_hash: Option<UInt256> = if manifest.start_height == 0 {
            None
        } else {
            Some(manifest.start_prev_hash)
        };
        let mut pending_span: Option<(u32, u32)> = None;
        let mut section2_done = manifest.start_height >= manifest.traceable_window_start;
        let mut section3_prev_hash = if manifest.traceable_window_start == 1 {
            manifest.genesis_hash
        } else {
            manifest.window_prev_hash
        };
        let mut section3_prev_ts: Option<u64> = None;
        let mut section3_prev_primary: Option<u8> = None;
        let mut traceable_floor_set = false;
        let validators_count = usize::try_from(settings.validators_count.max(1)).unwrap_or(7) as u8;
        let mut section3_tip_matched = manifest.traceable_window_start > manifest.tip_height;
        let mut next_log_height = manifest.start_height.saturating_add(500_000);

        let push_ancient_span = |start_idx: u32,
                                 count: u32,
                                 end_hash: UInt256,
                                 pending: &mut Vec<NcspBatchItem>,
                                 pending_txs: &mut usize,
                                 pending_headers: &mut usize,
                                 summary: &mut ImportNcspSummary,
                                 next_log_h: &mut u32,
                                 verified_heights: &mut BTreeSet<u32>,
                                 verified_witnessed: &mut bool|
         -> Result<()> {
            pending.push(NcspBatchItem::EmptySpan {
                start_height: start_idx,
                count,
                end_block_hash: end_hash,
                traceable_headers: None,
            });
            *pending_headers += 1;
            summary.ancient_empty_spans += 1;
            summary.ancient_empty_blocks_folded += u64::from(count);
            let span_end = start_idx + count - 1;

            if epoch_map.contains_key(&span_end) || pending.len() >= MAX_MIXED_BATCH_ITEMS {
                flush_mixed_batch(system, pending, pending_txs, pending_headers, true)?;
                if let Some(anchor) = epoch_map.get(&span_end)
                    && verify_epoch_anchor(system, anchor, allow_unsigned_anchor)?
                {
                    verified_heights.insert(anchor.height);
                    if anchor.height >= min_required_anchor && anchor.witness.is_some() {
                        *verified_witnessed = true;
                    }
                    summary.epoch_roots_verified = verified_heights.len() as u64;
                }
            }
            if span_end >= *next_log_h {
                info!(
                    target: "neo::ncsp",
                    height = span_end,
                    tip = manifest.tip_height,
                    folded = summary.ancient_empty_blocks_folded,
                    tx_blocks = summary.ancient_tx_blocks,
                    elapsed_secs = format_args!("{:.1}", started.elapsed().as_secs_f64()),
                    "import-ncsp progress (section 2 ancient)"
                );
                while *next_log_h <= span_end {
                    *next_log_h = next_log_h.saturating_add(500_000);
                }
            }
            Ok(())
        };

        let eof_seen;
        loop {
            let mut tag_buf = [0u8; 1];
            match reader.read_exact(&mut tag_buf) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    bail!("unexpected EOF in NCSP stream before TAG_EOF");
                }
                Err(e) => return Err(e.into()),
            }
            match tag_buf[0] {
                TAG_SECTION2_FRAME => {
                    if section2_done {
                        bail!("unexpected Section 2 frame after Section 2 ended");
                    }
                    let records = read_section2_frame(&mut reader)?;
                    let preverified_hashes = preverify_ancient_tx_blocks(&records)?;

                    for (rec, pre_hash) in records.into_iter().zip(preverified_hashes) {
                        match rec {
                            AncientRecord::GenesisBlock(block) => {
                                if expected_height != 0 || block.index() != 0 {
                                    bail!("unexpected GenesisBlock at height {expected_height}");
                                }
                                let h = block.hash();
                                if h != local_genesis_hash {
                                    bail!("GenesisBlock hash mismatch in NCSP stream");
                                }
                                expected_height = 1;
                                prev_known_hash = Some(h);
                                if let Some(anchor) = epoch_map.get(&0)
                                    && verify_epoch_anchor(system, anchor, allow_unsigned_anchor)?
                                {
                                    verified_anchor_heights.insert(anchor.height);
                                    if anchor.height >= min_required_anchor
                                        && anchor.witness.is_some()
                                    {
                                        verified_witnessed_boundary_anchor = true;
                                    }
                                    summary.epoch_roots_verified =
                                        verified_anchor_heights.len() as u64;
                                }
                            }
                            AncientRecord::EmptySpan {
                                start_index,
                                count,
                                end_timestamp_ms: _,
                            } => {
                                if count == 0 || start_index != expected_height {
                                    bail!(
                                        "invalid Section 2 EmptySpan {start_index} (+{count}) at expected {expected_height}"
                                    );
                                }
                                if pending_span.is_some() {
                                    bail!(
                                        "consecutive implicit EmptySpan without lookahead hash at {start_index}"
                                    );
                                }
                                expected_height = start_index
                                    .checked_add(count)
                                    .context("ancient empty span height overflow")?;
                                prev_known_hash = None;
                                pending_span = Some((start_index, count));
                            }
                            AncientRecord::EmptySpanWithHash {
                                start_index,
                                count,
                                end_timestamp_ms: _,
                                end_block_hash,
                            } => {
                                if count == 0 || start_index != expected_height {
                                    bail!(
                                        "invalid Section 2 EmptySpanWithHash {start_index} (+{count}) at expected {expected_height}"
                                    );
                                }
                                if pending_span.is_some() {
                                    bail!(
                                        "preceding implicit EmptySpan lacks hash before {start_index}"
                                    );
                                }
                                push_ancient_span(
                                    start_index,
                                    count,
                                    end_block_hash,
                                    &mut pending_mixed,
                                    &mut pending_txs,
                                    &mut pending_headers,
                                    &mut summary,
                                    &mut next_log_height,
                                    &mut verified_anchor_heights,
                                    &mut verified_witnessed_boundary_anchor,
                                )?;
                                expected_height = start_index
                                    .checked_add(count)
                                    .context("ancient empty span height overflow")?;
                                prev_known_hash = Some(end_block_hash);
                            }
                            AncientRecord::UnsignedTxBlock {
                                unsigned_header,
                                transactions,
                            } => {
                                if unsigned_header.index != expected_height {
                                    bail!(
                                        "Section 2 tx block index mismatch: got {}, expected {expected_height}",
                                        unsigned_header.index
                                    );
                                }
                                if let Some((s_start, s_count)) = pending_span.take() {
                                    push_ancient_span(
                                        s_start,
                                        s_count,
                                        unsigned_header.previous_hash,
                                        &mut pending_mixed,
                                        &mut pending_txs,
                                        &mut pending_headers,
                                        &mut summary,
                                        &mut next_log_height,
                                        &mut verified_anchor_heights,
                                        &mut verified_witnessed_boundary_anchor,
                                    )?;
                                } else if let Some(expected_prev) = prev_known_hash
                                    && unsigned_header.previous_hash != expected_prev
                                {
                                    bail!(
                                        "Section 2 prev_hash mismatch at height {}: got {}, expected {expected_prev}",
                                        unsigned_header.index,
                                        unsigned_header.previous_hash
                                    );
                                }

                                let block_hash = pre_hash.expect("preverified tx block hash");
                                let header = Header::from_unsigned(
                                    unsigned_header,
                                    Witness::new(),
                                    Some(block_hash),
                                );
                                let tx_count = transactions.len();
                                let block_idx = header.index();
                                let block = Arc::new(Block {
                                    header,
                                    transactions,
                                });
                                if !pending_mixed.is_empty()
                                    && (pending_mixed.len() >= MAX_MIXED_BATCH_ITEMS
                                        || pending_txs.saturating_add(tx_count)
                                            > MAX_MIXED_BATCH_TXS)
                                {
                                    flush_mixed_batch(
                                        system,
                                        &mut pending_mixed,
                                        &mut pending_txs,
                                        &mut pending_headers,
                                        true,
                                    )?;
                                }
                                pending_txs = pending_txs.saturating_add(tx_count);
                                pending_headers += 1;
                                pending_mixed.push(NcspBatchItem::Block(block));
                                summary.ancient_tx_blocks += 1;
                                expected_height = block_idx
                                    .checked_add(1)
                                    .context("ancient height overflow")?;
                                prev_known_hash = Some(block_hash);

                                if epoch_map.contains_key(&block_idx) {
                                    flush_mixed_batch(
                                        system,
                                        &mut pending_mixed,
                                        &mut pending_txs,
                                        &mut pending_headers,
                                        true,
                                    )?;
                                    if let Some(anchor) = epoch_map.get(&block_idx)
                                        && verify_epoch_anchor(
                                            system,
                                            anchor,
                                            allow_unsigned_anchor,
                                        )?
                                    {
                                        verified_anchor_heights.insert(anchor.height);
                                        if anchor.height >= min_required_anchor
                                            && anchor.witness.is_some()
                                        {
                                            verified_witnessed_boundary_anchor = true;
                                        }
                                        summary.epoch_roots_verified =
                                            verified_anchor_heights.len() as u64;
                                    }
                                }
                            }
                        }
                    }
                }
                TAG_SECTION3_FRAME => {
                    if !section2_done {
                        if let Some((s_start, s_count)) = pending_span.take() {
                            let end_hash = if manifest.traceable_window_start == 1 {
                                manifest.genesis_hash
                            } else {
                                manifest.window_prev_hash
                            };
                            push_ancient_span(
                                s_start,
                                s_count,
                                end_hash,
                                &mut pending_mixed,
                                &mut pending_txs,
                                &mut pending_headers,
                                &mut summary,
                                &mut next_log_height,
                                &mut verified_anchor_heights,
                                &mut verified_witnessed_boundary_anchor,
                            )?;
                        }
                        flush_mixed_batch(
                            system,
                            &mut pending_mixed,
                            &mut pending_txs,
                            &mut pending_headers,
                            true,
                        )?;
                        if expected_height != manifest.traceable_window_start {
                            bail!(
                                "Section 2 ended at height {expected_height}, expected traceable_window_start {}",
                                manifest.traceable_window_start
                            );
                        }
                        section2_done = true;
                    }
                    if !traceable_floor_set && manifest.traceable_window_start > 1 {
                        system
                            .set_traceable_ledger_floor(
                                manifest.traceable_window_start,
                                manifest.window_prev_hash,
                            )
                            .map_err(anyhow::Error::msg)?;
                        traceable_floor_set = true;
                    }

                    let frame = read_section3_frame(&mut reader)?;
                    if frame.frame_start_height != expected_height {
                        bail!(
                            "Section 3 frame start mismatch: got {}, expected {expected_height}",
                            frame.frame_start_height
                        );
                    }

                    // 1) Compute tx MerkleRoots in parallel on Rayon.
                    let merkle_roots: Vec<UInt256> = frame
                        .tx_lists
                        .par_iter()
                        .map(|txs| {
                            if txs.is_empty() {
                                return Ok(UInt256::zero());
                            }
                            let hashes: Vec<UInt256> = txs
                                .iter()
                                .map(|tx| tx.try_hash().map_err(|e| anyhow::anyhow!("{e}")))
                                .collect::<Result<Vec<_>>>()?;
                            Ok(MerkleTree::compute_root(&hashes).unwrap_or_else(UInt256::zero))
                        })
                        .collect::<Result<Vec<_>>>()?;

                    // 2) Run continuous single-SHA256 UnsignedHeader chain recurrence.
                    let count = frame.frame_block_count as usize;
                    let mut version_iter = frame.versions_rle.iter().copied();
                    let mut cur_ver = version_iter.next().unwrap_or((0, 0));
                    let mut nc_iter = frame.next_consensus_rle.iter().copied();
                    let mut cur_nc = nc_iter.next().unwrap_or((0, UInt160::zero()));
                    let mut tx_cursor = 0usize;
                    let mut tx_lists_iter = frame.tx_lists.into_iter();
                    let mut reconstructed: Vec<(Header, UInt256, Vec<Transaction>)> =
                        Vec::with_capacity(count);

                    for i in 0..count {
                        let height = frame.frame_start_height + i as u32;
                        while cur_ver.0 == 0 {
                            cur_ver = version_iter.next().context("versions_rle exhausted")?;
                        }
                        cur_ver.0 -= 1;
                        let version = cur_ver.1;

                        while cur_nc.0 == 0 {
                            cur_nc = nc_iter.next().context("next_consensus_rle exhausted")?;
                        }
                        cur_nc.0 -= 1;
                        let next_consensus = cur_nc.1;

                        let timestamp = if i == 0 {
                            let ts = frame.first_timestamp;
                            if let Some(prev_ts) = section3_prev_ts
                                && ts <= prev_ts
                            {
                                bail!(
                                    "Section 3 non-increasing timestamp across frame boundary at {height}: {ts} <= {prev_ts}"
                                );
                            }
                            ts
                        } else {
                            let prev_ts = section3_prev_ts.expect("prev_ts initialized");
                            let dt = frame.delta_timestamps[i - 1];
                            let ts_i128 = i128::from(prev_ts) + i128::from(dt);
                            let ts = u64::try_from(ts_i128).with_context(|| {
                                format!("timestamp underflow/overflow at {height}")
                            })?;
                            if ts <= prev_ts {
                                bail!(
                                    "Section 3 non-increasing timestamp at {height}: {ts} <= {prev_ts}"
                                );
                            }
                            ts
                        };
                        section3_prev_ts = Some(timestamp);

                        let primary_index = if i == 0 {
                            frame.delta_primary_indices[0]
                        } else {
                            let prev_p = section3_prev_primary.expect("prev_primary initialized");
                            let expected_p = (prev_p + 1) % validators_count;
                            (expected_p + frame.delta_primary_indices[i]) % validators_count
                        };
                        if primary_index >= validators_count {
                            bail!(
                                "Section 3 primary_index {primary_index} >= validators_count {validators_count} at {height}"
                            );
                        }
                        section3_prev_primary = Some(primary_index);

                        let is_non_empty = (frame.non_empty_bitmap[i / 8] & (1 << (i & 7))) != 0;
                        let (merkle_root, txs) = if is_non_empty {
                            let root = merkle_roots[tx_cursor];
                            tx_cursor += 1;
                            let txs = tx_lists_iter.next().context("tx_lists exhausted")?;
                            (root, txs)
                        } else {
                            (UInt256::zero(), Vec::new())
                        };

                        let unsigned = UnsignedHeader {
                            version,
                            previous_hash: section3_prev_hash,
                            merkle_root,
                            timestamp,
                            nonce: frame.raw_nonces[i],
                            index: height,
                            primary_index,
                            next_consensus,
                        };
                        let block_hash = unsigned.hash();
                        let witness = if height == manifest.tip_height {
                            let expected_unsigned = manifest.tip_header.to_unsigned();
                            if unsigned != expected_unsigned
                                || block_hash != manifest.tip_header.hash()
                            {
                                bail!(
                                    "Section 3 reconstructed tip header at {height} does not match manifest tip_header (chain hash tamper detected!)"
                                );
                            }
                            section3_tip_matched = true;
                            manifest.tip_header.witness.clone()
                        } else {
                            Witness::new()
                        };
                        let header = Header::from_unsigned(unsigned, witness, Some(block_hash));
                        section3_prev_hash = block_hash;
                        reconstructed.push((header, block_hash, txs));
                    }

                    // 3) Coalesce traceable empty spans + tx/boundary blocks into large mixed MDBX batches.
                    let activations = collect_config_and_policy_activations(system);
                    let has_temp =
                        TemporaryStorage::has_any_valid_till_entries(&system.store_cache());
                    let huyao_height = settings.hardforks.get(&Hardfork::HfHuyao).copied();
                    let neo = NeoToken::new();
                    let has_future_gas = {
                        let cache = system.store_cache();
                        neo.has_gas_per_block_record_after(
                            cache.data_cache(),
                            frame.frame_start_height.saturating_add(1),
                        )
                    };

                    let mut idx = 0usize;
                    while idx < reconstructed.len() {
                        let (ref hdr, block_hash, ref txs) = reconstructed[idx];
                        let h = hdr.index();
                        let is_tip = h == manifest.tip_height;
                        if is_tip {
                            // Commit all predecessors so `verify_tip_header_witness` verifies
                            // against the live `tip_height - 1` locally replayed validators.
                            flush_mixed_batch(
                                system,
                                &mut pending_mixed,
                                &mut pending_txs,
                                &mut pending_headers,
                                false,
                            )?;
                            verify_tip_header_witness(system, &manifest.tip_header, &settings)?;
                            summary.tip_witness_verified = true;
                        }

                        let temp_sensitive = has_temp && huyao_height.is_some_and(|hh| h >= hh);
                        let gas_mut_here = has_future_gas
                            && neo.has_gas_per_block_record_at(
                                system.store_cache().data_cache(),
                                h.saturating_add(1),
                            );
                        let can_fold = txs.is_empty()
                            && !is_tip
                            && !activations.contains(&h)
                            && !temp_sensitive
                            && !gas_mut_here;

                        if can_fold {
                            let start_idx = idx;
                            let run_start_h = h;
                            let mut run_end_h = h;
                            let mut run_end_hash = block_hash;
                            idx += 1;
                            let max_span_len = (MAX_TRACEABLE_EMPTY_CHUNK as usize)
                                .min(MAX_MIXED_BATCH_ITEMS.saturating_sub(pending_headers).max(1));
                            while idx < reconstructed.len() && (idx - start_idx) < max_span_len {
                                let (ref nh, nhash, ref ntxs) = reconstructed[idx];
                                let nh_idx = nh.index();
                                let n_temp =
                                    has_temp && huyao_height.is_some_and(|hh| nh_idx >= hh);
                                let n_gas_mut = has_future_gas
                                    && neo.has_gas_per_block_record_at(
                                        system.store_cache().data_cache(),
                                        nh_idx.saturating_add(1),
                                    );
                                if !ntxs.is_empty()
                                    || nh_idx == manifest.tip_height
                                    || activations.contains(&nh_idx)
                                    || n_temp
                                    || epoch_map.contains_key(&run_end_h)
                                    || n_gas_mut
                                {
                                    break;
                                }
                                run_end_h = nh_idx;
                                run_end_hash = nhash;
                                idx += 1;
                            }
                            let span_len = (idx - start_idx) as u32;
                            let hdr_vec: Vec<(Header, UInt256)> = reconstructed[start_idx..idx]
                                .iter()
                                .map(|(h, hash, _)| (h.clone(), *hash))
                                .collect();
                            pending_mixed.push(NcspBatchItem::EmptySpan {
                                start_height: run_start_h,
                                count: span_len,
                                end_block_hash: run_end_hash,
                                traceable_headers: Some(hdr_vec),
                            });
                            pending_headers += span_len as usize;
                            summary.traceable_empty_blocks_folded += u64::from(span_len);

                            if epoch_map.contains_key(&run_end_h)
                                || pending_mixed.len() >= MAX_MIXED_BATCH_ITEMS
                                || pending_headers >= MAX_MIXED_BATCH_ITEMS
                            {
                                flush_mixed_batch(
                                    system,
                                    &mut pending_mixed,
                                    &mut pending_txs,
                                    &mut pending_headers,
                                    false,
                                )?;
                                if let Some(anchor) = epoch_map.get(&run_end_h)
                                    && verify_epoch_anchor(system, anchor, allow_unsigned_anchor)?
                                {
                                    verified_anchor_heights.insert(anchor.height);
                                    if anchor.height >= min_required_anchor
                                        && anchor.witness.is_some()
                                    {
                                        verified_witnessed_boundary_anchor = true;
                                    }
                                    summary.epoch_roots_verified =
                                        verified_anchor_heights.len() as u64;
                                }
                            }
                        } else {
                            let (hdr0, _, txs0) = std::mem::replace(
                                &mut reconstructed[idx],
                                (Header::new(), UInt256::zero(), Vec::new()),
                            );
                            let tx_count = txs0.len();
                            let h0 = hdr0.index();
                            if !pending_mixed.is_empty()
                                && (pending_mixed.len() >= MAX_MIXED_BATCH_ITEMS
                                    || pending_headers >= MAX_MIXED_BATCH_ITEMS
                                    || pending_txs.saturating_add(tx_count) > MAX_MIXED_BATCH_TXS)
                            {
                                flush_mixed_batch(
                                    system,
                                    &mut pending_mixed,
                                    &mut pending_txs,
                                    &mut pending_headers,
                                    false,
                                )?;
                            }
                            if tx_count > 0 {
                                summary.traceable_tx_blocks += 1;
                            }
                            pending_txs = pending_txs.saturating_add(tx_count);
                            pending_headers += 1;
                            pending_mixed.push(NcspBatchItem::Block(Arc::new(Block {
                                header: hdr0,
                                transactions: txs0,
                            })));
                            idx += 1;

                            if epoch_map.contains_key(&h0) {
                                flush_mixed_batch(
                                    system,
                                    &mut pending_mixed,
                                    &mut pending_txs,
                                    &mut pending_headers,
                                    false,
                                )?;
                                if let Some(anchor) = epoch_map.get(&h0)
                                    && verify_epoch_anchor(system, anchor, allow_unsigned_anchor)?
                                {
                                    verified_anchor_heights.insert(anchor.height);
                                    if anchor.height >= min_required_anchor
                                        && anchor.witness.is_some()
                                    {
                                        verified_witnessed_boundary_anchor = true;
                                    }
                                    summary.epoch_roots_verified =
                                        verified_anchor_heights.len() as u64;
                                }
                            }
                        }
                    }

                    flush_mixed_batch(
                        system,
                        &mut pending_mixed,
                        &mut pending_txs,
                        &mut pending_headers,
                        false,
                    )?;
                    expected_height = frame
                        .frame_start_height
                        .checked_add(frame.frame_block_count)
                        .context("Section 3 height overflow")?;
                }
                TAG_EOF => {
                    eof_seen = true;
                    break;
                }
                other => bail!("unknown NCSP stream tag 0x{other:02x}"),
            }
        }

        if !eof_seen {
            bail!("NCSP stream missing TAG_EOF terminator");
        }
        if let Some((s_start, s_count)) = pending_span.take() {
            let end_hash = if manifest.traceable_window_start <= manifest.tip_height {
                if manifest.traceable_window_start == 1 {
                    manifest.genesis_hash
                } else {
                    manifest.window_prev_hash
                }
            } else {
                manifest.tip_header.hash()
            };
            push_ancient_span(
                s_start,
                s_count,
                end_hash,
                &mut pending_mixed,
                &mut pending_txs,
                &mut pending_headers,
                &mut summary,
                &mut next_log_height,
                &mut verified_anchor_heights,
                &mut verified_witnessed_boundary_anchor,
            )?;
        }
        flush_mixed_batch(
            system,
            &mut pending_mixed,
            &mut pending_txs,
            &mut pending_headers,
            !section2_done,
        )?;
        if !section3_tip_matched {
            bail!("NCSP Section 3 stream ended without verifying tip_header hash chain");
        }
        if expected_height != manifest.tip_height.saturating_add(1) {
            bail!(
                "NCSP import ended at height {}, expected tip {}",
                expected_height.saturating_sub(1),
                manifest.tip_height
            );
        }
        if !summary.tip_witness_verified
            && manifest.tip_height > 0
            && manifest.traceable_window_start <= manifest.tip_height
        {
            bail!("NCSP tip_header consensus witness was not verified");
        }

        if let Some(handlers) = system.state_commit_handlers()
            && handlers.is_async_pipeline_enabled()
        {
            handlers
                .wait_until_height(manifest.tip_height, STATE_ROOT_WAIT_TIMEOUT)
                .map_err(|e| anyhow::anyhow!("wait Stage-B MPT tip: {e}"))?;
        }
        if let Some(anchor) = epoch_map.get(&manifest.tip_height)
            && verify_epoch_anchor(system, anchor, allow_unsigned_anchor)?
        {
            verified_anchor_heights.insert(anchor.height);
            if anchor.height >= min_required_anchor && anchor.witness.is_some() {
                verified_witnessed_boundary_anchor = true;
            }
            summary.epoch_roots_verified = verified_anchor_heights.len() as u64;
        }
        if verified_anchor_heights.len() != epoch_map.len() {
            let unverified: Vec<u32> = epoch_map
                .keys()
                .copied()
                .filter(|h| !verified_anchor_heights.contains(h))
                .take(8)
                .collect();
            bail!(
                "NCSP manifest declared {} epoch_roots, but only {} were hit and verified in stream (first unverified heights: {unverified:?})",
                epoch_map.len(),
                verified_anchor_heights.len()
            );
        }
        if has_ancient_folding && summary.epoch_roots_verified == 0 {
            bail!(
                "NCSP package with ancient empty-block folding completed without verifying any StateRoot anchor"
            );
        }
        if !cfg!(test)
            && has_ancient_folding
            && !pqc_sig_verified
            && !verified_witnessed_boundary_anchor
        {
            bail!(
                "NCSP package with ancient empty-block folding completed without verifying a committee-witnessed boundary StateRoot anchor (>= {min_required_anchor}) or an ML-DSA-65 package signature"
            );
        }

        match system.store().try_flush_durable() {
            Ok(()) => {}
            Err(neo_storage::error::StorageError::InvalidOperation { .. }) => {}
            Err(e) => bail!("durable store flush after NCSP import: {e}"),
        }
        if let Some(handlers) = system.state_commit_handlers() {
            handlers
                .sync_flat_history()
                .map_err(|e| anyhow::anyhow!("flat history sync after NCSP import: {e}"))?;
        }
        system
            .reanchor_runtime_caches_to_store_tip()
            .map_err(|e| anyhow::anyhow!("reanchor runtime caches after NCSP import: {e}"))?;
        Ok(())
    })();

    if let Some(h) = prev_skip_journal {
        h.set_async_fast_sync_skip_journal(false);
    }
    if !prev_fast_sync {
        system.context().disable_fast_sync_mode();
    }
    import_res?;

    summary.elapsed_secs = started.elapsed().as_secs_f64();
    Ok(summary)
}
