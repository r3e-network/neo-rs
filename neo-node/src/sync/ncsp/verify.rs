//! Tip header and committee `StateRoot` witness verification for `NCSP v3`.

use super::format::EpochRootAnchor;
use anyhow::{Result, bail};
use neo_execution::LedgerContract;
use neo_execution::NeoToken;
use neo_execution::ledger::{HEADER_VERIFY_GAS, verify_header_witness_against_hash};
use neo_execution::native::helpers::NativeHelpers;
use neo_primitives::consensus::required_signatures;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::contract_scripts::Contract;
use neo_protocol::payloads::{Header, Witness};
use neo_storage::persistence::PersistenceDataCache;
use neo_system::state_service::StateRoot;

/// Verifies the tip state-root committee witness carried in the package or
/// returned by an external anchor RPC against `snapshot`.
///
/// When a witness is present, both production and test imports run
/// `StateRoot.Verify` against designated state validators in the snapshot.
/// A missing witness returns `Ok(false)` so the caller can fall back to an
/// external signed root (or reject in production).
pub(crate) fn verify_tip_state_root_witness_with_snapshot(
    snapshot: &PersistenceDataCache,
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
            "NCSP v3 StateRoot witness verification failed at height {}",
            anchor.height
        );
    }
    Ok(true)
}

#[cfg(test)]
pub(crate) fn verify_tip_state_root_witness(
    system: &neo_system::NeoSystem,
    anchor: &EpochRootAnchor,
    settings: &ProtocolSettings,
) -> Result<bool> {
    let cache = system.store_cache();
    verify_tip_state_root_witness_with_snapshot(cache.data_cache(), anchor, settings)
}

/// Resolves the persisted verification script for a scriptless version-1 header
/// whose predecessor sits at `(start_index, start_hash)` and expects `expected_signer`.
///
/// Mirrors `Header.FindVerificationScript` / `Header.FindPersistedVerificationScript`
/// in Neo `v3.11.6` (PR #4874): consults `LedgerContract`'s O(1)
/// `PREFIX_LAST_HEADER_WITH_SCRIPT` index when `recorded.index() <= start_index`,
/// and otherwise walks backward stopping immediately at the first non-empty
/// verification script so stale scripts from earlier epochs are never returned.
pub(in crate::sync::ncsp) fn find_persisted_v1_verification_script_for_signer(
    snapshot: &PersistenceDataCache,
    start_index: u32,
    start_hash: &UInt256,
    expected_signer: &UInt160,
) -> Option<Vec<u8>> {
    let ledger = LedgerContract::new();
    if let Some(recorded) = ledger.get_last_header_with_script(snapshot).ok().flatten()
        && recorded.index() <= start_index
    {
        let script = recorded.witness.verification_script();
        return (!script.is_empty() && UInt160::from_script(script) == *expected_signer)
            .then(|| script.to_vec());
    }
    let mut next_hash = *start_hash;
    while !next_hash.is_zero() {
        let trimmed = ledger
            .get_trimmed_block(snapshot, &next_hash)
            .ok()
            .flatten()?;
        let script = trimmed.header.witness.verification_script();
        if !script.is_empty() {
            return (UInt160::from_script(script) == *expected_signer).then(|| script.to_vec());
        }
        next_hash = *trimmed.header.prev_hash();
    }
    None
}

/// Hydrates a version-1 header witness whose verification script was omitted
/// under Neo v3.11.6 (`HF_Iara`, PR #4874) using either the canonical BFT
/// multisig redeem script for `snapshot`'s validators (when `post_bft_address`
/// matches `expected_signer`) or a persisted preceding header carrying the
/// outgoing committee's script (for committee-rotation boundaries).
fn hydrate_v1_tip_witness_with_snapshot(
    snapshot: &PersistenceDataCache,
    tip_header: &Header,
    expected_signer: &UInt160,
    settings: &ProtocolSettings,
) -> Result<Witness> {
    if tip_header.version() < 1 || !tip_header.witness.verification_script().is_empty() {
        return Ok(tip_header.witness.clone());
    }
    let validators_count = usize::try_from(settings.validators_count.max(1)).unwrap_or(7);
    let validators = NeoToken::new()
        .get_next_block_validators_snapshot(snapshot, validators_count, settings)
        .map_err(|e| anyhow::anyhow!("compute validators for v1 tip witness hydration: {e}"))?;
    let post_bft_address = NativeHelpers::get_bft_address(&validators);
    if post_bft_address == *expected_signer {
        let threshold = required_signatures(validators.len());
        let redeem_script = Contract::create_multi_sig_redeem_script(threshold, &validators);
        return Ok(Witness::new_with_scripts(
            tip_header.witness.invocation_script().to_vec(),
            redeem_script,
        ));
    }
    if tip_header.index() > 0
        && let Some(script) = find_persisted_v1_verification_script_for_signer(
            snapshot,
            tip_header.index() - 1,
            tip_header.prev_hash(),
            expected_signer,
        )
    {
        return Ok(Witness::new_with_scripts(
            tip_header.witness.invocation_script().to_vec(),
            script,
        ));
    }
    Ok(tip_header.witness.clone())
}

/// Returns the exact witness verified against the cutoff or live tip validators.
pub(in crate::sync::ncsp) fn verify_tip_header_witness_with_prev(
    snapshot: &PersistenceDataCache,
    tip_header: &Header,
    prev_next_consensus: Option<UInt160>,
    settings: &ProtocolSettings,
) -> Result<Witness> {
    if tip_header.index() == 0 {
        return Ok(tip_header.witness.clone());
    }
    let validators_count = usize::try_from(settings.validators_count.max(1)).unwrap_or(7);
    let validators = NeoToken::new()
        .get_next_block_validators_snapshot(snapshot, validators_count, settings)
        .map_err(|e| anyhow::anyhow!("compute validators for tip witness verification: {e}"))?;
    let post_bft_address = NativeHelpers::get_bft_address(&validators);
    let committee_len = u32::try_from(settings.committee_members_count().max(1)).unwrap_or(21);
    let is_rotation_height = tip_header.index().is_multiple_of(committee_len);
    let expected_signer = if is_rotation_height
        && let Some(prev_nc) = prev_next_consensus
        && prev_nc != post_bft_address
    {
        // At a committee-rotation block (`H % committee_len == 0`), the post-block
        // snapshot already holds the next epoch's committee (`tip_header.next_consensus`),
        // whereas block `H` itself was signed by `block[H-1].next_consensus`.
        if *tip_header.next_consensus() != post_bft_address {
            bail!(
                "NCSP v3 rotation tip_header (height {}) next_consensus ({}) does not match post-block BFT address ({post_bft_address})",
                tip_header.index(),
                tip_header.next_consensus()
            );
        }
        prev_nc
    } else {
        post_bft_address
    };
    let witness =
        hydrate_v1_tip_witness_with_snapshot(snapshot, tip_header, &expected_signer, settings)?;
    if !verify_header_witness_against_hash(
        tip_header,
        settings,
        snapshot,
        &expected_signer,
        &witness,
        HEADER_VERIFY_GAS,
    ) {
        bail!(
            "NCSP v3 tip_header (height {}) BFT consensus witness failed verification against locally replayed validators ({expected_signer})",
            tip_header.index()
        );
    }
    Ok(witness)
}
