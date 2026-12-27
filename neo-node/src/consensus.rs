//! dBFT consensus wiring for neo-node.

use crate::config::DbftSettings;
use neo_consensus::{BlockData, ConsensusService, ValidatorInfo};
use neo_execution::contract::Contract;
use neo_execution::native::{NeoToken, helpers::NativeHelpers};
use neo_primitives::UInt256;
use neo_protocol::payloads::Transaction;
use neo_storage::persistence::Store;
use neo_wallets::Wallet;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::task::JoinHandle;

mod actor;
mod controller;
mod election;
use election::at_signing_tip;
pub(crate) use election::{Election, signing_tip_is_current, synchronized};
mod policy;
mod progress;
pub(crate) use progress::DbftProgress;
mod proposal;
mod recovery;
pub(crate) mod rpc;
mod secure_signer;
mod signer_factory;
mod watchdog;
pub(crate) use watchdog::RecoveryStatus;

#[cfg(test)]
mod tests;

pub(crate) use controller::DbftConsensusController;
pub(crate) use secure_signer::remote_signer_key;
pub(crate) use signer_factory::build_consensus_signer;

const CONSENSUS_STATE_KEY: [u8; 1] = [0xf4];

fn load_validators(system: &neo_system::NeoSystem) -> Vec<neo_cryptography::ECPoint> {
    let store_cache = system.store_cache();
    let snapshot = store_cache.data_cache();
    let settings = system.settings();
    let validators_count = settings.validators_count.max(0) as usize;
    NeoToken::new()
        .get_next_block_validators_snapshot(snapshot, validators_count, settings)
        .unwrap_or_else(|_| settings.standby_validators())
}

fn compute_next_consensus(
    system: &neo_system::NeoSystem,
    block_index: u32,
    current_validators: &[neo_cryptography::ECPoint],
) -> neo_primitives::UInt160 {
    let settings = system.settings();
    if NativeHelpers::should_refresh_committee(block_index, settings.committee_members_count()) {
        let store_cache = system.store_cache();
        let snapshot = store_cache.data_cache();
        if let Ok(next_validators) =
            NeoToken::new().compute_next_block_validators_snapshot(snapshot, settings)
            && !next_validators.is_empty()
        {
            return NativeHelpers::get_bft_address(&next_validators);
        }
    }
    NativeHelpers::get_bft_address(current_validators)
}

/// Neo v3.11.6 (`ConsensusContext.ReadCarriesVerificationScript`, PR #4874 / neo-node#1171):
/// determines whether a version-1 block being produced must carry its verification script.
fn read_carries_verification_script(
    system: &neo_system::NeoSystem,
    version: u32,
    prev_hash: &UInt256,
) -> bool {
    if version == 0 {
        return true;
    }
    let store_cache = system.store_cache();
    let snapshot = store_cache.data_cache();
    let ledger = neo_execution::native::LedgerContract::new();
    let Ok(Some(prev)) = ledger.get_trimmed_block(snapshot, prev_hash) else {
        return true;
    };
    if prev.header.version() == 0 {
        return true;
    }
    let Ok(Some(last_with_script)) = ledger.get_last_header_with_script(snapshot) else {
        return true;
    };
    neo_primitives::UInt160::from_script(last_with_script.witness.verification_script())
        != *prev.header.next_consensus()
}

#[cfg(test)]
fn find_signing_key(
    wallet: &Arc<dyn Wallet>,
    validators: &[neo_cryptography::ECPoint],
) -> Option<u8> {
    validators
        .iter()
        .enumerate()
        .find_map(|(index, public_key)| {
            let script_hash = Contract::create_signature_contract(public_key.clone()).script_hash();
            let account = wallet.get_account(&script_hash)?;
            (index <= u8::MAX as usize && !account.is_locked() && account.has_key())
                .then_some(index as u8)
        })
}

pub(crate) fn find_signing_key_for_signer(
    signer: &dyn neo_consensus::ConsensusSigner,
    validators: &[neo_cryptography::ECPoint],
) -> Option<u8> {
    validators
        .iter()
        .enumerate()
        .find_map(|(index, public_key)| {
            let script_hash = Contract::create_signature_contract(public_key.clone()).script_hash();
            (index <= u8::MAX as usize && signer.can_sign(&script_hash)).then_some(index as u8)
        })
}

pub(super) fn ensure_signer_can_validate(
    system: &Arc<neo_system::NeoSystem>,
    signer: &dyn neo_consensus::ConsensusSigner,
) -> Result<(), String> {
    let next_index = system.current_block_index().checked_add(1).ok_or_else(|| {
        "dBFT cannot start because the next block height overflows u32".to_string()
    })?;
    let validators = load_validators(system);
    if validators.is_empty() {
        return Err(format!(
            "dBFT validator mode has no validators at next block height {next_index}"
        ));
    }
    if find_signing_key_for_signer(signer, &validators).is_none() {
        return Err(format!(
            "dBFT validator mode requires an unlocked validator key or consensus-authorized signer key matching a validator at next block height {next_index}"
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn ensure_wallet_can_validate(
    system: &Arc<neo_system::NeoSystem>,
    wallet: &Arc<dyn Wallet>,
) -> Result<(), String> {
    let next_index = system.current_block_index().checked_add(1).ok_or_else(|| {
        "dBFT cannot start because the next block height overflows u32".to_string()
    })?;
    let validators = load_validators(system);
    if validators.is_empty() {
        return Err(format!(
            "dBFT validator mode has no validators at next block height {next_index}"
        ));
    }
    if find_signing_key(wallet, &validators).is_none() {
        return Err(format!(
            "dBFT validator mode requires an unlocked validator key at next block height {next_index}; refusing to start a node that cannot produce blocks"
        ));
    }
    Ok(())
}

/// The first missed snapshot gets one quick retry. Prolonged read pressure
/// falls back to the existing watchdog cadence, without a busy loop.
#[derive(Clone, Copy)]
struct PendingProposalRequest {
    max_count: usize,
    retry_at: Option<tokio::time::Instant>,
}

/// Cached proposal candidate selection invalidated on parent change, verified
/// mempool revision, selection cap, or validator-rejected set changes.
#[derive(Debug, Clone)]
struct CandidateBlockTemplate {
    block_index: u32,
    prev_hash: UInt256,
    verified_revision: u64,
    quarantine_revision: u64,
    firewall_revision: u64,
    max_count: usize,
    rejected_hashes: HashSet<UInt256>,
    hashes: Vec<UInt256>,
    transactions: HashMap<UInt256, Transaction>,
}

impl CandidateBlockTemplate {
    fn matches(
        &self,
        (block_index, prev_hash): (u32, UInt256),
        verified_revision: u64,
        quarantine_revision: u64,
        firewall_revision: u64,
        max_count: usize,
        rejected_hashes: &HashSet<UInt256>,
    ) -> bool {
        self.block_index == block_index
            && self.prev_hash == prev_hash
            && self.verified_revision == verified_revision
            && self.quarantine_revision == quarantine_revision
            && self.firewall_revision == firewall_revision
            && self.max_count == max_count
            && &self.rejected_hashes == rejected_hashes
    }

    fn matches_meta_without_revision(
        &self,
        (block_index, prev_hash): (u32, UInt256),
        quarantine_revision: u64,
        firewall_revision: u64,
        max_count: usize,
        rejected_hashes: &HashSet<UInt256>,
    ) -> bool {
        self.block_index == block_index
            && self.prev_hash == prev_hash
            && self.quarantine_revision == quarantine_revision
            && self.firewall_revision == firewall_revision
            && self.max_count == max_count
            && self.hashes.len() == max_count
            && rejected_hashes.is_empty()
            && self.rejected_hashes.is_empty()
    }
}

/// One coherent observation of the actor's admission decision for a height.
/// A spawned task may still be waiting for its first peer or ledger snapshot.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) enum DbftRound {
    #[default]
    Waiting,
    /// Only the initial admission check can report a peer shortage.
    InitialSyncPeers {
        committed: u32,
        observed: usize,
        minimum: usize,
    },
    SignerUnavailable(u32),
    Standby(u32),
    Validating {
        height: u32,
        sample: Option<progress::RoundSample>,
    },
}

impl DbftRound {
    fn matches_committed_height(self, height: u32) -> bool {
        match self {
            // Admission samples the committed tip. A later decision refers
            // to the successor block the validator may sign.
            Self::InitialSyncPeers { committed, .. } => committed == height,
            Self::SignerUnavailable(next)
            | Self::Standby(next)
            | Self::Validating { height: next, .. } => height.checked_add(1) == Some(next),
            Self::Waiting => false,
        }
    }
}

struct ConsensusActor {
    system: Arc<neo_system::NeoSystem>,
    settings: DbftSettings,
    signer: Arc<dyn neo_consensus::ConsensusSigner>,
    service: Option<ConsensusService>,
    round: Arc<parking_lot::Mutex<DbftRound>>,
    watchdog: Option<Arc<watchdog::Watchdog>>,
    stopping: tokio_util::sync::CancellationToken,
    event_rx: Option<tokio::sync::mpsc::Receiver<neo_consensus::ConsensusEvent>>,
    proposal_transactions: HashMap<UInt256, Transaction>,
    candidate_template: Option<CandidateBlockTemplate>,
    pending_proposal_request: Option<PendingProposalRequest>,
    pending_authorization: Option<actor::BlockRetry>,
    pending_block: Option<BlockData>,
    missing_transactions: Option<HashSet<UInt256>>,
    proposal_fetches: HashMap<UInt256, proposal::ProposalFetch>,
    proposal_rejected: bool,
    current_block_index: Option<u32>,
    current_view: u8,
    current_prev_hash: Option<UInt256>,
    prev_timestamp: Option<u64>,
    /// Monotonically latched once `HF_Iara` activates (`ConsensusContext._iaraEnabled`).
    iara_enabled: bool,
    /// Whether the block currently being produced must carry its verification script.
    carries_verification_script: bool,
    last_persist_instant: Option<std::time::Instant>,
    validators: Vec<neo_cryptography::ECPoint>,
    validator_infos: Vec<ValidatorInfo>,
    my_index: Option<u8>,
    recovery_path: PathBuf,
    recovery_store: Option<Arc<dyn Store>>,
    recovery_requested: bool,
    shadow_canary: Result<Option<Arc<crate::ops::shadow_canary::ShadowCanaryGuard>>, String>,
    flight_recorder: crate::ops::flight_recorder::FlightRecorder,
}
