//! The signer attests to execution history. We still check ledger continuity,
//! receipt coverage, the consensus header and the state commitment ourselves.

use super::{format::Manifest, *};
use crate::sync::ncsp::format::EpochRootAnchor;
use crate::sync::ncsp::state_snapshot::bootstrap::{anchor_window_start, verify_ledger_vm_states};
use crate::sync::ncsp::verify::{
    verify_tip_header_witness_with_prev, verify_tip_state_root_witness_with_snapshot,
};
use neo_execution::ledger::validation::header::validate_header_against_previous_versioned;
use neo_execution::ledger::{
    read_traceable_ledger_floor, validate_block_version, validate_primary_index,
};
use neo_protocol::payloads::Witness;
use neo_system::state_service::commit_handlers::{
    read_state_root_record, read_validated_state_root_record,
};

/// First non-genesis height at which the importer will check every receipt.
/// Keep preflight and actual ledger validation on this same boundary.
pub(super) fn first_log_height(h: &SnapshotHistory) -> Result<u32> {
    let logs = h
        .application_logs
        .as_ref()
        .context("missing NCSP logs policy")?;
    let first = h
        .compact_through
        .unwrap_or(0)
        .checked_add(1)
        .context("no height after compact cutoff")?;
    ensure!(
        first <= h.height,
        "cannot label an unexecuted tip as an indexed log"
    );
    let retained = match logs.retention_blocks {
        Some(n) => h
            .height
            .saturating_sub(n.checked_sub(1).context("zero NCSP logs retention")?),
        None => 1,
    };
    Ok(first.max(retained))
}

pub(super) struct Tip {
    pub hash: UInt256,
    pub transactions: Vec<UInt256>,
    pub witness: Option<Witness>,
    pub logs_from: Option<u32>,
    referenced_transactions: u64,
}

impl Tip {
    /// Each retained reference resolves to a distinct body at its own height.
    /// Equal counts therefore exclude extra bodies without a chain-wide hash set.
    pub(super) fn check_body_count(&self, bodies: u64) -> Result<()> {
        ensure!(
            bodies == self.referenced_transactions,
            "NCSP retained transaction body count {bodies} differs from {} block references",
            self.referenced_transactions
        );
        Ok(())
    }
}

pub(super) fn source_anchor(cache: &StoreCache) -> Result<(u32, UInt256, UInt256)> {
    let ledger = LedgerContract::new();
    let tip = ledger.current_index(cache)?;
    ensure!(tip > 0, "an indexed NCSP requires a non-genesis tip");
    let hash = ledger.current_hash(cache)?;
    let root = read_state_root_record(cache, tip)
        .map_err(anyhow::Error::msg)?
        .context("enable StateService and wait for the tip root before exporting indexes")?;
    Ok((tip, hash, root.root_hash))
}

/// With an unsigned tip, a cold StateRootStore would otherwise infer
/// progress from the last transported signature without checking it.
pub(super) fn verified_previous_root(
    cache: &StoreCache,
    settings: &ProtocolSettings,
    height: u32,
) -> Result<neo_system::state_service::StateRoot> {
    let local = read_state_root_record(cache, height)
        .map_err(anyhow::Error::msg)?
        .context("missing local record for previous StateRoot")?;
    let signed = read_validated_state_root_record(cache, height)
        .map_err(anyhow::Error::msg)?
        .context("missing signature for previous StateRoot")?;
    ensure!(
        local.version == signed.version && local.root_hash == signed.root_hash,
        "previous StateRoot at {height} differs from local state"
    );
    ensure!(
        signed.verify(settings, cache.data_cache()),
        "invalid previous StateRoot witness at {height}"
    );
    Ok(signed)
}

/// Compare every retained height to the chain of trimmed headers and the
/// transaction bodies. Only the genesis-to-window gap of an explicitly
/// compact source is allowed. Verify logs at or after the retained horizon.
pub(super) fn check(
    cache: &StoreCache,
    settings: &ProtocolSettings,
    manifest: &Manifest,
    logs: Option<&ApplicationLogsService>,
    progress: &crate::sync::progress::SyncProgress,
) -> Result<Tip> {
    use crate::sync::progress::{Phase, Unit};
    let h = &manifest.history;
    let ledger = LedgerContract::new();
    let (tip, hash, root_hash) = source_anchor(cache)?;
    ensure!(
        tip == h.height
            && hash.to_string() == h.block_hash
            && root_hash.to_string() == h.state_root,
        "indexed NCSP commitments disagree with the restored tip"
    );
    let genesis = neo_execution::ledger::create_genesis_block(settings).hash();
    ensure!(
        manifest.genesis == genesis.to_string() && h.network == settings.network,
        "indexed NCSP network or genesis mismatch"
    );
    ensure!(
        read_traceable_ledger_floor(cache).unwrap_or(1) == h.ledger_from,
        "indexed NCSP has an inconsistent traceable floor"
    );
    let window = ledger.max_traceable_blocks_snapshot(cache, settings)?;
    ensure!(
        h.ledger_from <= anchor_window_start(tip, window, None)?,
        "indexed NCSP lacks the required traceable window"
    );
    crate::sync::ncsp::oracle::required_window_start(cache.data_cache(), h.ledger_from)?;

    let receipts = logs.map(|l| l.store().try_snapshot()).transpose()?;
    let logs_from = receipts.as_ref().map(|_| first_log_height(h)).transpose()?;
    let mut previous: Option<neo_protocol::payloads::Header> = None;
    let mut signer = None;
    let mut transactions = Vec::new();
    let mut referenced_transactions = 0u64;
    let mut seen_in_block = std::collections::HashSet::new();
    // The retained window can start well above genesis. Count actual
    // checked blocks, never credit the omitted prefix as verified.
    let total = u64::from(
        tip.checked_sub(h.ledger_from)
            .context("invalid ledger window")?,
    ) + 2;
    progress.update(Phase::CheckingLedger, Unit::Blocks, 0, Some(total));
    for (checked, height) in (1_u64..).zip(std::iter::once(0).chain(h.ledger_from..=tip)) {
        let block_hash = ledger
            .get_block_hash_by_index(cache, height)?
            .with_context(|| format!("missing NCSP block hash at {height}"))?;
        let block = ledger
            .get_trimmed_block(cache, &block_hash)?
            .with_context(|| format!("missing NCSP block {height}"))?;
        let header = block.header;
        ensure!(
            header.index() == height && header.hash() == block_hash,
            "inconsistent NCSP header at {height}"
        );
        if block.hashes.len() > 1 {
            seen_in_block.clear();
            ensure!(
                block.hashes.iter().all(|hash| seen_in_block.insert(*hash)),
                "duplicate transaction reference in NCSP block at {height}"
            );
        }
        let merkle =
            neo_cryptography::MerkleTree::compute_root(&block.hashes).unwrap_or_else(UInt256::zero);
        ensure!(
            header.merkle_root() == &merkle,
            "invalid NCSP Merkle root at {height}"
        );
        if height == 0 {
            ensure!(block_hash == genesis, "incorrect indexed NCSP genesis");
        } else if let Some(prev) = &previous
            && prev.index().checked_add(1) == Some(height)
        {
            validate_header_against_previous_versioned(
                &header,
                settings,
                prev.version(),
                prev.index(),
                &prev.hash(),
                prev.timestamp(),
            )
            .map_err(|why| anyhow::anyhow!("invalid NCSP header at {height}: {why}"))?;
            signer = Some(*prev.next_consensus());
        } else {
            ensure!(
                height == h.ledger_from
                    && height > 1
                    && ledger.get_block_hash_by_index(cache, height - 1)?.as_ref()
                        == Some(header.prev_hash()),
                "missing or inconsistent NCSP window predecessor at {height}"
            );
            validate_block_version(header.version())?;
            validate_primary_index(header.primary_index(), settings.validators_count)?;
        }
        for tx in &block.hashes {
            let state = ledger
                .get_transaction_state(cache, tx)?
                .with_context(|| format!("missing NCSP transaction {tx} at {height}"))?;
            ensure!(
                state.block_index() == height && state.try_transaction_hash()? == *tx,
                "NCSP transaction height or hash mismatch at {height}"
            );
            verify_ledger_vm_states(settings, height, &[state.vm_state_raw()])?;
        }
        referenced_transactions += block.hashes.len() as u64;
        if let (Some(view), Some(first)) = (&receipts, logs_from)
            && height >= first
        {
            ApplicationLogsService::check_snapshot_block(
                view.as_ref(),
                height,
                &block_hash,
                &block.hashes,
            )
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("incomplete NCSP receipts at {height}"))?;
        }
        if height == tip {
            ensure!(
                block_hash == hash,
                "NCSP tip pointer disagrees with height index"
            );
            transactions = block.hashes;
        }
        previous = Some(header);
        if checked.is_multiple_of(4096) || height == tip {
            progress.update(Phase::CheckingLedger, Unit::Blocks, checked, Some(total));
        }
    }

    let header = previous.context("missing NCSP tip header")?;
    verify_tip_header_witness_with_prev(cache.data_cache(), &header, signer, settings)?;
    // Both representations are served to readers. An invalid signature in
    // one must not be masked by a valid signature (or absence) in the other.
    let local = read_state_root_record(cache, tip).map_err(anyhow::Error::msg)?;
    let validated = read_validated_state_root_record(cache, tip).map_err(anyhow::Error::msg)?;
    let mut witness = None;
    for state in [validated, local].into_iter().flatten() {
        ensure!(
            state.root_hash == root_hash
                && state.version
                    == neo_system::state_service::StateRoot::new_current(tip, root_hash).version,
            "StateRoot version or hash differs from NCSP tip"
        );
        if let Some(signature) = state.witness {
            verify_tip_state_root_witness_with_snapshot(
                cache.data_cache(),
                &EpochRootAnchor {
                    height: tip,
                    root_hash,
                    witness: Some(signature.clone()),
                },
                settings,
            )?;
            witness.get_or_insert(signature);
        }
    }
    Ok(Tip {
        hash,
        transactions,
        witness,
        logs_from,
        referenced_transactions,
    })
}
