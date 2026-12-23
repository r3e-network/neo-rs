//! Epoch and tip witness verification for `NCSP v1` import.

use super::super::format::{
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

pub(super) fn verify_epoch_anchor(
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

/// Verifies the tip state-root committee witness already carried in the package
/// against the supplied snapshot.
///
/// When a witness is present, production and test imports run `StateRoot.Verify`
/// against designated state validators in the snapshot. A missing witness returns
/// `Ok(false)` so the caller can accept an external signed root.
pub(crate) fn verify_tip_state_root_witness_with_snapshot(
    snapshot: &neo_storage::persistence::PersistenceDataCache,
    anchor: &EpochRootAnchor,
    settings: &ProtocolSettings,
) -> Result<bool> {
    if anchor.height == 0 {
        return Ok(false);
    }
    let Some(witness) = &anchor.witness else {
        return Ok(false);
    };
    let mut state_root = StateRoot::new_current(anchor.height, anchor.root_hash);
    state_root.witness = Some(witness.clone());
    if !state_root.verify(settings, snapshot) {
        bail!(
            "NCSP v2 StateRoot witness verification failed at height {}",
            anchor.height
        );
    }
    Ok(true)
}

/// Verifies the tip state-root committee witness already carried in the package.
pub(crate) fn verify_tip_state_root_witness(
    system: &NeoSystem,
    anchor: &EpochRootAnchor,
    settings: &ProtocolSettings,
) -> Result<bool> {
    let cache = system.store_cache();
    verify_tip_state_root_witness_with_snapshot(cache.data_cache(), anchor, settings)
}

pub(crate) fn verify_tip_header_witness_with_snapshot(
    snapshot: &neo_storage::persistence::PersistenceDataCache,
    tip_header: &Header,
    settings: &ProtocolSettings,
) -> Result<()> {
    if tip_header.index() == 0 {
        return Ok(());
    }
    let validators_count = usize::try_from(settings.validators_count.max(1)).unwrap_or(7);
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

pub(crate) fn verify_tip_header_witness(
    system: &NeoSystem,
    tip_header: &Header,
    settings: &ProtocolSettings,
) -> Result<()> {
    let cache = system.store_cache();
    verify_tip_header_witness_with_snapshot(cache.data_cache(), tip_header, settings)
}

pub(super) fn collect_config_and_policy_activations(system: &NeoSystem) -> BTreeSet<u32> {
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

pub(super) fn decode_signed_le_u32(bytes: &[u8]) -> Option<u32> {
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

pub(super) fn flush_mixed_batch(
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
pub(super) fn preverify_ancient_tx_blocks(
    records: &[AncientRecord],
) -> Result<Vec<Option<UInt256>>> {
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
