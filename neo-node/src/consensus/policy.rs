use super::*;

use neo_consensus::{ProposalLimits, ProposalPolicy};
use neo_execution::native::LedgerContract;
use neo_execution::native::ledger_contract::HashOrIndex;
use neo_primitives::codec::Serializable;
use neo_protocol::payloads::{Header, TransactionAttribute, Witness};
use neo_vm::{OpCode, ScriptBuilder};
use tracing::warn;

pub(super) fn fetch_block_timestamp(system: &neo_system::NeoSystem, index: u32) -> Option<u64> {
    let store_cache = system.store_cache();
    let ledger = LedgerContract::new();
    ledger
        .get_block(&store_cache, HashOrIndex::Index(index))
        .ok()
        .flatten()
        .map(|block| block.header.timestamp())
}

pub(super) fn extract_signature(witness: &Witness) -> Option<Vec<u8>> {
    let invocation = witness.invocation_script();
    if invocation.len() != 66 {
        return None;
    }
    if invocation[0] != OpCode::PUSHDATA1.byte() || invocation[1] != 0x40 {
        return None;
    }
    Some(invocation[2..66].to_vec())
}

/// Builds the proposal policy service for one round: consensus limits from the
/// node settings plus the header/witness overhead of the active validator set.
pub(super) fn build_proposal_policy(
    system: &neo_system::NeoSystem,
    settings: &DbftSettings,
    validators: &[neo_cryptography::ECPoint],
    carries_verification_script: bool,
) -> ProposalPolicy {
    let protocol = system.settings();
    let limits = ProposalLimits::new(
        protocol.max_transactions_per_block as usize,
        settings.max_block_size as usize,
        settings.max_block_system_fee,
    );
    let required_signatures = neo_consensus::required_signatures(validators.len());
    ProposalPolicy::new(
        limits,
        estimate_header_size(validators, required_signatures, carries_verification_script),
    )
}

fn estimate_header_size(
    validators: &[neo_cryptography::ECPoint],
    m: usize,
    carries_verification_script: bool,
) -> usize {
    if validators.is_empty() || m == 0 {
        return 0;
    }

    let dummy_sig = vec![0u8; 64];
    let mut builder = ScriptBuilder::new();
    for _ in 0..m {
        builder.emit_push(&dummy_sig);
    }
    let invocation = builder.to_array();
    let verification = if carries_verification_script {
        Contract::create_multi_sig_redeem_script(m, validators)
    } else {
        Vec::new()
    };
    let witness = Witness::new_with_scripts(invocation, verification);
    let mut header = Header::new();
    header.witness = witness;
    header.size()
}

pub(super) fn conflicts_with_context_indexed(
    tx: &Transaction,
    proposed_hashes: &std::collections::HashSet<UInt256>,
    existing_conflicts: &std::collections::HashSet<UInt256>,
) -> bool {
    if tx.attributes().iter().any(|attr| {
        matches!(attr, TransactionAttribute::Conflicts(c) if proposed_hashes.contains(&c.hash))
    }) {
        warn!(target: "neo", tx_hash = %tx.hash(), "transaction conflicts with proposed set");
        return true;
    }

    if existing_conflicts.contains(&tx.hash()) {
        warn!(target: "neo", tx_hash = %tx.hash(), "existing transaction conflicts with new tx");
        return true;
    }
    false
}

pub(super) fn extend_conflict_hashes(
    tx: &Transaction,
    into: &mut std::collections::HashSet<UInt256>,
) {
    for attr in tx.attributes() {
        if let TransactionAttribute::Conflicts(conflicts) = attr {
            into.insert(conflicts.hash);
        }
    }
}

#[cfg(test)]
pub(super) fn conflicts_with_context(
    tx: &Transaction,
    proposed_hashes: &std::collections::HashSet<UInt256>,
    existing: &HashMap<UInt256, Transaction>,
) -> bool {
    let mut existing_conflicts = std::collections::HashSet::new();
    for other in existing.values() {
        extend_conflict_hashes(other, &mut existing_conflicts);
    }
    conflicts_with_context_indexed(tx, proposed_hashes, &existing_conflicts)
}

#[cfg(not(test))]
#[allow(dead_code)]
fn conflicts_with_context_unused_marker() {}

pub(super) fn signer_accounts(tx: &Transaction) -> Vec<neo_primitives::UInt160> {
    tx.signers().iter().map(|signer| signer.account).collect()
}
