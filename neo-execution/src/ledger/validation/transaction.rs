use super::attribute::{attribute_network_fee, verify_attribute_at_height};
use super::transaction_context::TransactionVerificationContext;
use super::transaction_witness::{
    StandardWitnessVerification, check_transaction_witness, classify_standard_witness,
    verify_standard_witness,
};
use crate::error::{CoreError, CoreResult};
use crate::helper::Helper;
use crate::{LedgerContract, PolicyContract, TransactionPresence};
use neo_primitives::codec::Serializable;
use neo_primitives::{UInt160, VerifyResult};
use neo_protocol::hardfork::Hardfork;
use neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;
use neo_protocol::payloads::{Transaction, TransactionAttributeType};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::signing_data::{self, SIGN_DATA_LENGTH};
use neo_storage::persistence::PersistenceDataCache;
use num_bigint::BigInt;
use rustc_hash::FxHashMap;

/// Computes the canonical network-prefixed signing payload for `transaction`.
pub fn transaction_sign_data(transaction: &Transaction, network: u32) -> CoreResult<Vec<u8>> {
    signing_data::get_sign_data_vec(transaction, network)
        .map_err(|error| CoreError::invalid_operation(error.to_string()))
}

/// Computes the fixed-size transaction sign data on the stack, warning and returning
/// `None` on failure — the shared failure surface of all verification paths.
fn transaction_sign_data_array_or_invalid(
    transaction: &Transaction,
    network: u32,
) -> Option<[u8; SIGN_DATA_LENGTH]> {
    match signing_data::get_sign_data(transaction, network) {
        Ok(data) => Some(data),
        Err(error) => {
            tracing::warn!("Failed to get transaction sign data: {error:?}");
            None
        }
    }
}

/// Immutable-snapshot validation cache for batch transaction verification.
///
/// Precomputes block height, policy parameters, fee constants, and caches
/// repeated account-blocked / balance lookups across a batch validated against
/// a single `&PersistenceDataCache` (such as mempool reverification after a
/// persisted block).
#[derive(Debug)]
pub struct SnapshotValidationCache {
    height: u32,
    ledger_current_index: u32,
    max_valid_until_block_increment: u32,
    max_traceable_blocks: u32,
    fee_per_byte: i64,
    exec_fee_factor: i64,
    signature_contract_cost: i64,
    echidna_enabled: bool,
    iara_enabled: bool,
    blocked_accounts: FxHashMap<UInt160, bool>,
    payer_balances: FxHashMap<(UInt160, Option<UInt160>), BigInt>,
}

/// Hard entry cap for per-snapshot validation caches so spam with random
/// signers cannot grow heap usage unboundedly between block commits.
pub(crate) const MAX_SNAPSHOT_VALIDATION_CACHE_ENTRIES: usize = 8_192;

impl SnapshotValidationCache {
    /// Creates a validation cache bound to `snapshot` at the snapshot's current ledger index.
    ///
    /// Returns `Err` when the ledger tip pointer or policy fee integers cannot be
    /// read — callers must treat that as `VerifyResult::Invalid` rather than
    /// falling back to genesis / protocol defaults.
    pub fn try_new(
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
    ) -> CoreResult<Self> {
        let current_index = LedgerContract::new().current_index(snapshot)?;
        Self::try_for_height_with_ledger_index(snapshot, settings, current_index, current_index)
    }

    /// Returns the cached ledger block height this validation cache is bound to.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Returns the cached `MaxTraceableBlocks` policy ceiling at this height.
    #[inline]
    #[must_use]
    pub const fn max_traceable_blocks(&self) -> u32 {
        self.max_traceable_blocks
    }

    /// Returns the `(ledger_current_index, max_traceable_blocks)` pair used by
    /// transaction-presence checks so callers can prefetch those checks.
    pub(crate) fn presence_params(&self) -> (u32, u32) {
        (self.ledger_current_index, self.max_traceable_blocks)
    }

    /// Creates a validation cache bound to `snapshot` evaluated at `height`.
    pub fn try_for_height(
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        height: u32,
    ) -> CoreResult<Self> {
        let ledger_current_index = LedgerContract::new().current_index(snapshot)?;
        Self::try_for_height_with_ledger_index(snapshot, settings, height, ledger_current_index)
    }

    fn try_for_height_with_ledger_index(
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        height: u32,
        ledger_current_index: u32,
    ) -> CoreResult<Self> {
        let policy = PolicyContract::new();
        let max_valid_until_block_increment =
            policy.get_max_valid_until_block_increment_snapshot(snapshot, settings)?;
        let max_traceable_blocks = PolicyContract::get_max_traceable_blocks_snapshot(snapshot)
            .unwrap_or(settings.max_traceable_blocks);
        let fee_per_byte = policy.get_fee_per_byte_snapshot(snapshot)?;
        let exec_fee_factor =
            policy.get_exec_fee_factor_with_decimals_snapshot(snapshot, settings, height)?;
        let signature_contract_cost =
            Helper::signature_contract_cost(settings, height.saturating_add(1), exec_fee_factor);
        let echidna_enabled = settings.is_hardfork_enabled(Hardfork::HfEchidna, height);
        let iara_enabled = PolicyContract::is_hardfork_enabled(
            settings,
            snapshot,
            Hardfork::HfIara,
            height.saturating_add(1),
        );

        Ok(Self {
            height,
            ledger_current_index,
            max_valid_until_block_increment,
            max_traceable_blocks,
            fee_per_byte,
            exec_fee_factor,
            signature_contract_cost,
            echidna_enabled,
            iara_enabled,
            blocked_accounts: FxHashMap::default(),
            payer_balances: FxHashMap::default(),
        })
    }

    /// Runs cheap state-dependent checks that require neither witness execution
    /// nor a verification context (size, witness count, HF_Iara SystemFee cap,
    /// validity window, blocked signers, attributes, and fee-per-byte coverage).
    pub fn verify_state_dependent_precheck(
        &mut self,
        transaction: &Transaction,
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
    ) -> VerifyResult {
        if transaction.size() > MAX_TRANSACTION_SIZE {
            return VerifyResult::OverSize;
        }
        let signers = transaction.signers();
        if signers.len() != transaction.witnesses().len() {
            return VerifyResult::Invalid;
        }
        if transaction.system_fee() > crate::application_engine::MAX_GAS && self.iara_enabled {
            return VerifyResult::Invalid;
        }
        if transaction.valid_until_block() <= self.height {
            return VerifyResult::Expired;
        }
        if transaction.valid_until_block()
            > self
                .height
                .saturating_add(self.max_valid_until_block_increment)
        {
            return VerifyResult::NotYetValid;
        }
        let policy = PolicyContract::new();
        for signer in signers {
            let blocked = match self.blocked_accounts.entry(signer.account) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    match policy.is_blocked_snapshot(snapshot, &signer.account) {
                        Ok(value) => *entry.insert(value),
                        Err(_) => return VerifyResult::Invalid,
                    }
                }
            };
            if blocked {
                return VerifyResult::PolicyFail;
            }
        }
        let mut attributes_fee = 0i64;
        for attribute in transaction.attributes() {
            if attribute.type_id() == TransactionAttributeType::NotaryAssisted
                && !self.echidna_enabled
            {
                return VerifyResult::InvalidAttribute;
            }
            if !verify_attribute_at_height(attribute, settings, snapshot, transaction, self.height)
            {
                return VerifyResult::InvalidAttribute;
            }
            attributes_fee = attributes_fee.saturating_add(attribute_network_fee(
                attribute,
                snapshot,
                transaction,
            ));
        }
        let size_fee = (transaction.size() as i64).saturating_mul(self.fee_per_byte);
        if transaction
            .network_fee()
            .saturating_sub(size_fee)
            .saturating_sub(attributes_fee)
            < 0
        {
            return VerifyResult::InsufficientFunds;
        }
        VerifyResult::Succeed
    }

    /// Runs state-dependent verification using cached snapshot parameters for a
    /// transaction whose standard witnesses were already checked.
    pub fn verify_state_dependent_preverified_refs(
        &mut self,
        transaction: &Transaction,
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
        context: Option<&TransactionVerificationContext>,
        conflicts_list: &[&Transaction],
    ) -> VerifyResult {
        self.verify_state_dependent_preverified_refs_with_deadline(
            transaction,
            settings,
            snapshot,
            context,
            conflicts_list,
            None,
        )
    }

    /// Runs state-dependent verification using cached snapshot parameters with an
    /// optional wall-clock witness execution deadline.
    pub fn verify_state_dependent_preverified_refs_with_deadline(
        &mut self,
        transaction: &Transaction,
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
        context: Option<&TransactionVerificationContext>,
        conflicts_list: &[&Transaction],
        witness_deadline: Option<std::time::Instant>,
    ) -> VerifyResult {
        verify_transaction_state_dependent_core(
            transaction,
            settings,
            snapshot,
            self.height,
            Some(self.ledger_current_index),
            context,
            conflicts_list.iter().copied(),
            false,
            None,
            None,
            Some(self),
            witness_deadline,
            None,
        )
    }

    /// Runs state-dependent verification using cached snapshot parameters and
    /// pre-classified standard witness outcomes from state-independent verification.
    /// `prefetched_presence` optionally supplies a presence result computed off the
    /// critical path; it is consumed only at the exact point the inline query would run.
    pub(crate) fn verify_state_dependent_with_classified(
        &mut self,
        transaction: &Transaction,
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
        context: Option<&TransactionVerificationContext>,
        classified: &[StandardWitnessVerification],
        prefetched_presence: Option<TransactionPresence>,
    ) -> VerifyResult {
        verify_transaction_state_dependent_core(
            transaction,
            settings,
            snapshot,
            self.height,
            Some(self.ledger_current_index),
            context,
            std::iter::empty::<&Transaction>(),
            false,
            Some(classified),
            prefetched_presence,
            Some(self),
            None,
            None,
        )
    }

    /// Runs state-dependent verification using cached snapshot parameters,
    /// optional pre-classified standard witnesses, optional prefetched on-chain
    /// presence verdict, and an optional pre-custom-witness gate.
    #[allow(clippy::too_many_arguments)]
    pub fn verify_state_dependent_classified_refs_with_gate_and_presence(
        &mut self,
        transaction: &Transaction,
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
        classified: Option<&[StandardWitnessVerification]>,
        prefetched_presence: Option<TransactionPresence>,
        context: Option<&TransactionVerificationContext>,
        conflicts_list: &[&Transaction],
        witness_deadline: Option<std::time::Instant>,
        before_custom_witness: Option<&dyn Fn() -> Result<(), VerifyResult>>,
    ) -> VerifyResult {
        verify_transaction_state_dependent_core(
            transaction,
            settings,
            snapshot,
            self.height,
            Some(self.ledger_current_index),
            context,
            conflicts_list.iter().copied(),
            false,
            classified,
            prefetched_presence,
            Some(self),
            witness_deadline,
            before_custom_witness,
        )
    }

    /// Runs full state-dependent verification using cached snapshot parameters.
    pub fn verify_state_dependent_refs(
        &mut self,
        transaction: &Transaction,
        settings: &ProtocolSettings,
        snapshot: &PersistenceDataCache,
        context: Option<&TransactionVerificationContext>,
        conflicts_list: &[&Transaction],
    ) -> VerifyResult {
        verify_transaction_state_dependent_core(
            transaction,
            settings,
            snapshot,
            self.height,
            Some(self.ledger_current_index),
            context,
            conflicts_list.iter().copied(),
            true,
            None,
            None,
            Some(self),
            None,
            None,
        )
    }
}

/// Performs full state-independent and state-dependent verification of `transaction`.
pub fn verify_transaction(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[Transaction],
) -> VerifyResult {
    let classified = match verify_transaction_state_independent_classified(transaction, settings) {
        Ok(classified) => classified,
        Err(result) => return result,
    };
    let Ok(height) = LedgerContract::new().current_index(snapshot) else {
        return VerifyResult::Invalid;
    };
    verify_transaction_state_dependent_core(
        transaction,
        settings,
        snapshot,
        height,
        Some(height),
        context,
        conflicts_list.iter(),
        false,
        Some(&classified),
        None,
        None,
        None,
        None,
    )
}

/// Performs state-dependent verification of `transaction` at the current ledger height.
pub fn verify_transaction_state_dependent(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[Transaction],
) -> VerifyResult {
    let Ok(height) = LedgerContract::new().current_index(snapshot) else {
        return VerifyResult::Invalid;
    };
    verify_transaction_state_dependent_at_height(
        transaction,
        settings,
        snapshot,
        height,
        context,
        conflicts_list,
    )
}

/// Performs state-dependent verification assuming state-independent signature
/// verification has already succeeded (skips redundant ECDSA re-verification on
/// standard single-signature and multi-signature witnesses).
pub fn verify_transaction_state_dependent_preverified(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[Transaction],
) -> VerifyResult {
    let Ok(height) = LedgerContract::new().current_index(snapshot) else {
        return VerifyResult::Invalid;
    };
    verify_transaction_state_dependent_core(
        transaction,
        settings,
        snapshot,
        height,
        Some(height),
        context,
        conflicts_list.iter(),
        false,
        None,
        None,
        None,
        None,
        None,
    )
}

/// Variant of [`verify_transaction_state_dependent`] accepting borrowed `&Transaction` references
/// to avoid cloning conflicting transactions in mempool verification loops.
pub fn verify_transaction_state_dependent_refs(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[&Transaction],
) -> VerifyResult {
    let Ok(height) = LedgerContract::new().current_index(snapshot) else {
        return VerifyResult::Invalid;
    };
    verify_transaction_state_dependent_inner(
        transaction,
        settings,
        snapshot,
        height,
        context,
        conflicts_list.iter().copied(),
        true,
    )
}

/// Variant of [`verify_transaction_state_dependent_preverified`] accepting borrowed
/// `&Transaction` references to avoid cloning conflicting transactions in mempool verification loops.
pub fn verify_transaction_state_dependent_preverified_refs(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[&Transaction],
) -> VerifyResult {
    verify_transaction_state_dependent_preverified_refs_with_deadline(
        transaction,
        settings,
        snapshot,
        context,
        conflicts_list,
        None,
    )
}

/// Variant of [`verify_transaction_state_dependent_preverified_refs`] imposing an
/// optional wall-clock `witness_deadline` on custom-contract witness VM execution
/// (for unconfirmed mempool admission; pass `None` for deterministic replay).
pub fn verify_transaction_state_dependent_preverified_refs_with_deadline(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[&Transaction],
    witness_deadline: Option<std::time::Instant>,
) -> VerifyResult {
    verify_transaction_state_dependent_preverified_refs_with_gate(
        transaction,
        settings,
        snapshot,
        context,
        conflicts_list,
        witness_deadline,
        None,
    )
}

/// Variant of [`verify_transaction_state_dependent_preverified_refs_with_deadline`]
/// accepting an optional `before_custom_witness` gate invoked once right before
/// the first non-standard custom-contract witness VM execution.
///
/// Allows full mempool admission to return exact C# v3.11.3 pre-VM `VerifyResult`
/// errors (`Expired`, `NotYetValid`, `AlreadyExists`, `HasConflicts`, `PolicyFail`,
/// `InvalidAttribute`, `InsufficientFunds`) on full pools without spinning up a
/// custom-witness VM for transactions that cannot beat the pool eviction floor.
pub fn verify_transaction_state_dependent_preverified_refs_with_gate(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[&Transaction],
    witness_deadline: Option<std::time::Instant>,
    before_custom_witness: Option<&dyn Fn() -> Result<(), VerifyResult>>,
) -> VerifyResult {
    let Ok(height) = LedgerContract::new().current_index(snapshot) else {
        return VerifyResult::Invalid;
    };
    verify_transaction_state_dependent_core(
        transaction,
        settings,
        snapshot,
        height,
        Some(height),
        context,
        conflicts_list.iter().copied(),
        false,
        None,
        None,
        None,
        witness_deadline,
        before_custom_witness,
    )
}

/// Variant of [`verify_transaction_state_dependent_preverified_refs_with_gate`]
/// reusing an already-read ledger `height`, optional pre-classified standard
/// witness list, and optional prefetched presence verdict.
#[allow(clippy::too_many_arguments)]
pub fn verify_transaction_state_dependent_classified_refs_with_gate(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    known_height: Option<u32>,
    classified: Option<&[StandardWitnessVerification]>,
    prefetched_presence: Option<TransactionPresence>,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[&Transaction],
    witness_deadline: Option<std::time::Instant>,
    before_custom_witness: Option<&dyn Fn() -> Result<(), VerifyResult>>,
) -> VerifyResult {
    let height = match known_height {
        Some(h) => h,
        None => match LedgerContract::new().current_index(snapshot) {
            Ok(h) => h,
            Err(_) => return VerifyResult::Invalid,
        },
    };
    verify_transaction_state_dependent_core(
        transaction,
        settings,
        snapshot,
        height,
        Some(height),
        context,
        conflicts_list.iter().copied(),
        false,
        classified,
        prefetched_presence,
        None,
        witness_deadline,
        before_custom_witness,
    )
}

/// Performs state-dependent verification of `transaction` at the specified `height`.
pub fn verify_transaction_state_dependent_at_height(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    height: u32,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: &[Transaction],
) -> VerifyResult {
    verify_transaction_state_dependent_inner(
        transaction,
        settings,
        snapshot,
        height,
        context,
        conflicts_list.iter(),
        true,
    )
}

fn verify_transaction_state_dependent_inner<'a, I>(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    height: u32,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: I,
    verify_standard_signatures: bool,
) -> VerifyResult
where
    I: IntoIterator<Item = &'a Transaction>,
{
    verify_transaction_state_dependent_core(
        transaction,
        settings,
        snapshot,
        height,
        None,
        context,
        conflicts_list,
        verify_standard_signatures,
        None,
        None,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn verify_transaction_state_dependent_core<'a, I>(
    transaction: &Transaction,
    settings: &ProtocolSettings,
    snapshot: &PersistenceDataCache,
    height: u32,
    known_ledger_current_index: Option<u32>,
    context: Option<&TransactionVerificationContext>,
    conflicts_list: I,
    verify_standard_signatures: bool,
    preclassified_witnesses: Option<&[StandardWitnessVerification]>,
    prefetched_presence: Option<TransactionPresence>,
    mut batch_cache: Option<&mut SnapshotValidationCache>,
    witness_deadline: Option<std::time::Instant>,
    mut before_custom_witness: Option<&dyn Fn() -> Result<(), VerifyResult>>,
) -> VerifyResult
where
    I: IntoIterator<Item = &'a Transaction>,
{
    let policy = PolicyContract::new();
    // Neo v3.11.6 (`Transaction.VerifyStateDependent`, PR #4915): cap SystemFee at MaxGas from HF_Iara.
    if transaction.system_fee() > crate::application_engine::MAX_GAS {
        let iara_enabled = match batch_cache.as_ref() {
            Some(cache) => cache.iara_enabled,
            None => PolicyContract::is_hardfork_enabled(
                settings,
                snapshot,
                Hardfork::HfIara,
                height.saturating_add(1),
            ),
        };
        if iara_enabled {
            return VerifyResult::Invalid;
        }
    }
    let max_increment = match batch_cache.as_ref() {
        Some(cache) => cache.max_valid_until_block_increment,
        None => match policy.get_max_valid_until_block_increment_snapshot(snapshot, settings) {
            Ok(value) => value,
            Err(_) => return VerifyResult::Invalid,
        },
    };
    if transaction.valid_until_block() <= height {
        return VerifyResult::Expired;
    }
    if transaction.valid_until_block() > height.saturating_add(max_increment) {
        return VerifyResult::NotYetValid;
    }
    let signers = transaction.signers();
    if signers.len() != transaction.witnesses().len() {
        return VerifyResult::Invalid;
    }
    let ledger_contract = LedgerContract::new();
    let (ledger_current_index, max_traceable_blocks) = match batch_cache.as_ref() {
        Some(cache) => (cache.ledger_current_index, cache.max_traceable_blocks),
        None => {
            let ledger_current_index = match known_ledger_current_index {
                Some(index) => index,
                None => match ledger_contract.current_index(snapshot) {
                    Ok(index) => index,
                    Err(_) => return VerifyResult::Invalid,
                },
            };
            let max_traceable_blocks = PolicyContract::get_max_traceable_blocks_snapshot(snapshot)
                .unwrap_or(settings.max_traceable_blocks);
            (ledger_current_index, max_traceable_blocks)
        }
    };
    let presence = match prefetched_presence {
        Some(presence) => presence,
        None => {
            let Ok(tx_hash) = transaction.try_hash() else {
                return VerifyResult::Invalid;
            };
            match ledger_contract.check_transaction_presence_for_signers(
                snapshot,
                &tx_hash,
                signers.iter().map(|signer| &signer.account),
                ledger_current_index,
                max_traceable_blocks,
            ) {
                Ok(presence) => presence,
                Err(_) => return VerifyResult::Invalid,
            }
        }
    };
    match presence {
        TransactionPresence::Absent => {}
        TransactionPresence::Exists => return VerifyResult::AlreadyExists,
        TransactionPresence::Conflicts => return VerifyResult::HasConflicts,
    }
    for signer in signers {
        let blocked = if let Some(cache) = batch_cache.as_deref_mut() {
            if let Some(&cached) = cache.blocked_accounts.get(&signer.account) {
                cached
            } else {
                match policy.is_blocked_snapshot(snapshot, &signer.account) {
                    Ok(value) => {
                        if cache.blocked_accounts.len() < MAX_SNAPSHOT_VALIDATION_CACHE_ENTRIES {
                            cache.blocked_accounts.insert(signer.account, value);
                        }
                        value
                    }
                    Err(_) => return VerifyResult::Invalid,
                }
            }
        } else {
            match policy.is_blocked_snapshot(snapshot, &signer.account) {
                Ok(value) => value,
                Err(_) => return VerifyResult::Invalid,
            }
        };
        if blocked {
            return VerifyResult::PolicyFail;
        }
    }
    if let Some(ctx) = context {
        let balance_ok = if let Some(cache) = batch_cache.as_deref_mut() {
            ctx.check_transaction_with_balance_cache(
                transaction,
                conflicts_list,
                snapshot,
                &mut cache.payer_balances,
            )
        } else {
            ctx.check_transaction(transaction, conflicts_list, snapshot)
        };
        if !balance_ok {
            return VerifyResult::InsufficientFunds;
        }
    }
    let echidna_enabled = match batch_cache.as_ref() {
        Some(cache) => cache.echidna_enabled,
        None => settings.is_hardfork_enabled(Hardfork::HfEchidna, height),
    };
    let mut attributes_fee = 0i64;
    for attribute in transaction.attributes() {
        if attribute.type_id() == TransactionAttributeType::NotaryAssisted && !echidna_enabled {
            return VerifyResult::InvalidAttribute;
        }
        if !verify_attribute_at_height(attribute, settings, snapshot, transaction, height) {
            return VerifyResult::InvalidAttribute;
        }
        attributes_fee =
            attributes_fee.saturating_add(attribute_network_fee(attribute, snapshot, transaction));
    }
    let fee_per_byte = match batch_cache.as_ref() {
        Some(cache) => cache.fee_per_byte,
        None => match policy.get_fee_per_byte_snapshot(snapshot) {
            Ok(value) => value,
            Err(_) => return VerifyResult::Invalid,
        },
    };
    let size_fee = (transaction.size() as i64).saturating_mul(fee_per_byte);
    let mut net_fee_datoshi = transaction
        .network_fee()
        .saturating_sub(size_fee)
        .saturating_sub(attributes_fee);
    if net_fee_datoshi < 0 {
        return VerifyResult::InsufficientFunds;
    }
    let max_verification_gas = Helper::MAX_VERIFICATION_GAS;
    if net_fee_datoshi > max_verification_gas {
        net_fee_datoshi = max_verification_gas;
    }
    // v3.11.2: read the factor with full decimals at the current index and let
    // the shape-aware cost helpers apply `ApplyExecFeeFactor`.
    let (exec_fee_factor, signature_contract_cost) = match batch_cache.as_ref() {
        Some(cache) => (cache.exec_fee_factor, Some(cache.signature_contract_cost)),
        None => match policy.get_exec_fee_factor_with_decimals_snapshot(snapshot, settings, height)
        {
            Ok(value) => (value, None),
            Err(_) => return VerifyResult::Invalid,
        },
    };
    let sign_data = if verify_standard_signatures {
        let Some(data) = transaction_sign_data_array_or_invalid(transaction, settings.network)
        else {
            return VerifyResult::Invalid;
        };
        Some(data)
    } else {
        None
    };
    let verify_height = height.saturating_add(1);
    for (i, signer) in signers.iter().enumerate() {
        let hash = &signer.account;
        let witness = &transaction.witnesses()[i];
        let witness_check = if let Some(pre) = preclassified_witnesses {
            Ok(pre[i])
        } else {
            match sign_data.as_ref() {
                Some(data) => verify_standard_witness(hash, witness, data),
                None => classify_standard_witness(hash, witness),
            }
        };
        match witness_check {
            // The cost helpers already apply the execution-fee factor
            // (`ApplyExecFeeFactor`); the hardfork gates use the verification
            // index (current height + 1), mirroring `Transaction.Verify`.
            Ok(StandardWitnessVerification::Signature) => {
                let cost = signature_contract_cost.unwrap_or_else(|| {
                    Helper::signature_contract_cost(settings, verify_height, exec_fee_factor)
                });
                net_fee_datoshi = net_fee_datoshi.saturating_sub(cost);
            }
            Ok(StandardWitnessVerification::MultiSignature(parameters)) => {
                net_fee_datoshi =
                    net_fee_datoshi.saturating_sub(Helper::multi_signature_contract_cost(
                        settings,
                        verify_height,
                        exec_fee_factor,
                        &parameters,
                    ));
            }
            Ok(StandardWitnessVerification::NonStandard) => {
                if let Some(gate) = before_custom_witness.take()
                    && let Err(early) = gate()
                {
                    return early;
                }
                let fee = match check_transaction_witness(
                    transaction,
                    settings,
                    snapshot,
                    hash,
                    witness,
                    net_fee_datoshi,
                    witness_deadline,
                ) {
                    Ok(consumed) => consumed,
                    Err(result) => return result,
                };
                net_fee_datoshi = net_fee_datoshi.saturating_sub(fee);
            }
            Err(result) => return result,
        }
        if net_fee_datoshi < 0 {
            return VerifyResult::InsufficientFunds;
        }
    }
    VerifyResult::Succeed
}

/// Performs state-independent validation (size, script, signers, and standard witnesses) of `transaction`.
pub fn verify_transaction_state_independent(
    transaction: &Transaction,
    settings: &ProtocolSettings,
) -> VerifyResult {
    match verify_transaction_state_independent_classified(transaction, settings) {
        Ok(_) => VerifyResult::Succeed,
        Err(result) => result,
    }
}

/// Inline-storage wrapper for per-witness classifications (zero heap allocation
/// for transactions with `<= 4` witnesses, which covers >99.9% of Neo N3 traffic).
#[derive(Debug, Clone)]
pub enum ClassifiedWitnesses {
    /// Inline buffer for up to 4 witnesses.
    Inline {
        /// Classified witness outcomes.
        items: [StandardWitnessVerification; 4],
        /// Number of populated entries in `items`.
        len: u8,
    },
    /// Heap buffer for transactions with more than 4 witnesses.
    Heap(Vec<StandardWitnessVerification>),
}

impl ClassifiedWitnesses {
    /// Returns the classified witness slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[StandardWitnessVerification] {
        match self {
            Self::Inline { items, len } => &items[..usize::from(*len)],
            Self::Heap(vec) => vec.as_slice(),
        }
    }
}

/// Performs state-independent validation and returns inline-buffered witness
/// classifications (zero heap allocation for `<= 4` signers).
pub fn verify_transaction_state_independent_classified_inline(
    transaction: &Transaction,
    settings: &ProtocolSettings,
) -> Result<ClassifiedWitnesses, VerifyResult> {
    if transaction.size() > MAX_TRANSACTION_SIZE {
        return Err(VerifyResult::OverSize);
    }
    if neo_vm::validate_strict_script(transaction.script()).is_err() {
        return Err(VerifyResult::InvalidScript);
    }
    let signers = transaction.signers();
    if signers.len() != transaction.witnesses().len() {
        return Err(VerifyResult::Invalid);
    }
    let Some(sign_data) = transaction_sign_data_array_or_invalid(transaction, settings.network)
    else {
        return Err(VerifyResult::Invalid);
    };
    if signers.len() <= 4 {
        let mut items = [StandardWitnessVerification::NonStandard; 4];
        for (i, signer) in signers.iter().enumerate() {
            let witness = &transaction.witnesses()[i];
            items[i] = verify_standard_witness(&signer.account, witness, &sign_data)?;
        }
        return Ok(ClassifiedWitnesses::Inline {
            items,
            len: signers.len() as u8,
        });
    }
    let mut classified = Vec::with_capacity(signers.len());
    for (i, signer) in signers.iter().enumerate() {
        let witness = &transaction.witnesses()[i];
        let kind = verify_standard_witness(&signer.account, witness, &sign_data)?;
        classified.push(kind);
    }
    Ok(ClassifiedWitnesses::Heap(classified))
}

/// Performs state-independent validation and returns the per-witness standard
/// verification classification so subsequent state-dependent fee checks can
/// skip re-parsing witness scripts.
pub fn verify_transaction_state_independent_classified(
    transaction: &Transaction,
    settings: &ProtocolSettings,
) -> Result<Vec<StandardWitnessVerification>, VerifyResult> {
    verify_transaction_state_independent_classified_inline(transaction, settings).map(|c| match c {
        ClassifiedWitnesses::Inline { items, len } => items[..usize::from(len)].to_vec(),
        ClassifiedWitnesses::Heap(v) => v,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::{UInt160, WitnessScope};
    use neo_protocol::payloads::Signer;
    use neo_protocol::witness::Witness;
    use neo_vm::OpCode;

    #[test]
    fn local_witness_deadline_is_not_an_invalid_transaction_verdict() {
        let settings = ProtocolSettings::default_settings();
        let snapshot = PersistenceDataCache::new(false);
        let check = |opcode: OpCode, deadline| {
            let mut tx = Transaction::new();
            let witness = Witness::new_with_scripts(vec![], vec![opcode.byte()]);
            tx.set_signers(vec![Signer::new(witness.script_hash(), WitnessScope::NONE)]);
            tx.set_witnesses(vec![witness]);
            tx.set_system_fee(1);
            tx.set_network_fee(100_000_000);
            tx.set_valid_until_block(42);
            tx.set_script(vec![OpCode::PUSH1.byte()]);
            verify_transaction_state_dependent_preverified_refs_with_deadline(
                &tx,
                &settings,
                &snapshot,
                None,
                &[],
                deadline,
            )
        };
        assert_eq!(check(OpCode::PUSH1, None), VerifyResult::Succeed);
        assert_eq!(check(OpCode::PUSH0, None), VerifyResult::Invalid);
        assert_eq!(check(OpCode::ABORT, None), VerifyResult::Invalid);
        assert_eq!(
            check(OpCode::PUSH1, Some(std::time::Instant::now())),
            VerifyResult::LocalFailure
        );
        assert_eq!(check(OpCode::PUSH1, None), VerifyResult::Succeed);
    }

    fn transaction_with_oversized_script() -> Transaction {
        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(0x0102_0304);
        tx.set_system_fee(1);
        tx.set_network_fee(100_000_000);
        tx.set_valid_until_block(42);
        tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
        tx.set_attributes(Vec::new());
        tx.set_script(vec![OpCode::NOP.byte(); u16::MAX as usize + 1]);
        tx.set_witnesses(vec![Witness::empty()]);
        tx
    }

    #[test]
    fn get_sign_data_rejects_unserializable_transaction() {
        let tx = transaction_with_oversized_script();
        let settings = ProtocolSettings::default_settings();
        assert!(transaction_sign_data(&tx, settings.network).is_err());
    }

    #[test]
    fn helper_get_sign_data_vec_rejects_unserializable_transaction() {
        let tx = transaction_with_oversized_script();
        let settings = ProtocolSettings::default_settings();
        assert!(signing_data::get_sign_data_vec(&tx, settings.network).is_err());
    }

    #[test]
    fn verify_state_independent_rejects_unserializable_sign_data() {
        let tx = transaction_with_oversized_script();
        let settings = ProtocolSettings::default_settings();
        assert_eq!(
            verify_transaction_state_independent(&tx, &settings),
            VerifyResult::Invalid
        );
    }

    #[test]
    fn verify_state_dependent_rejects_unserializable_sign_data() {
        let tx = transaction_with_oversized_script();
        let settings = ProtocolSettings::default_settings();
        let snapshot = PersistenceDataCache::new(true);
        assert_eq!(
            verify_transaction_state_dependent_at_height(&tx, &settings, &snapshot, 1, None, &[]),
            VerifyResult::Invalid,
        );
    }

    #[test]
    fn snapshot_validation_cache_try_new_fails_closed_when_genesis_exists_without_pointer() {
        use crate::native::ledger_contract::keys::block_hash_storage_key;

        let snapshot = PersistenceDataCache::new(false);
        snapshot.add(
            block_hash_storage_key(LedgerContract::ID, 0),
            neo_storage::StorageItem::from_bytes(
                neo_primitives::UInt256::zero().to_array().to_vec(),
            ),
        );
        let settings = ProtocolSettings::default_settings();
        assert!(
            SnapshotValidationCache::try_new(&snapshot, &settings).is_err(),
            "cache must not expect()/unwrap a missing current-block pointer after genesis"
        );
        assert_eq!(
            verify_transaction(&Transaction::new(), &settings, &snapshot, None, &[]),
            VerifyResult::Invalid
        );
    }

    #[test]
    fn notary_assisted_attribute_uses_echidna_at_current_height() {
        let mut settings = ProtocolSettings::default_settings();
        settings.hardforks.insert(Hardfork::HfEchidna, 10);

        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(1);
        tx.set_system_fee(1);
        tx.set_network_fee(100_000_000);
        tx.set_valid_until_block(42);
        tx.set_signers(vec![Signer::new(UInt160::zero(), WitnessScope::NONE)]);
        tx.set_attributes(vec![
            neo_protocol::payloads::TransactionAttribute::NotaryAssisted(
                neo_protocol::payloads::NotaryAssisted::new(1),
            ),
        ]);
        tx.set_script(vec![OpCode::RET.byte()]);
        tx.set_witnesses(vec![Witness::empty()]);

        let snapshot = PersistenceDataCache::new(true);
        // At height = 9 < 10 -> Echidna gate rejects NotaryAssisted first.
        assert_eq!(
            verify_transaction_state_dependent_at_height(&tx, &settings, &snapshot, 9, None, &[]),
            VerifyResult::InvalidAttribute,
        );
        // At height = 10 -> passes Echidna hardfork gate (proceeds to Notary deposit/witness check).
        let at_10 =
            verify_transaction_state_dependent_at_height(&tx, &settings, &snapshot, 10, None, &[]);
        assert!(matches!(
            at_10,
            VerifyResult::InsufficientFunds
                | VerifyResult::Invalid
                | VerifyResult::InvalidSignature
                | VerifyResult::Succeed
                | VerifyResult::InvalidAttribute
        ));
        // More specifically: verify that a valid NotaryAssisted signer ordering fails only if Notary signers are missing, OR give Notary signer so attribute passes verify_attribute_at_height too!
        use crate::NativeContract as _;
        let notary_hash = crate::Notary::new().hash();
        tx.set_signers(vec![
            Signer::new(UInt160::zero(), WitnessScope::NONE),
            Signer::new(notary_hash, WitnessScope::NONE),
        ]);
        tx.set_witnesses(vec![Witness::empty(), Witness::empty()]);
        // At height 9 < 10 -> Echidna is not enabled at height 9, so it returns InvalidAttribute.
        assert_eq!(
            verify_transaction_state_dependent_at_height(&tx, &settings, &snapshot, 9, None, &[]),
            VerifyResult::InvalidAttribute,
        );
        // At height 10 == 10 enables HfEchidna, so it advances past InvalidAttribute to InsufficientFunds/InvalidSignature.
        let result_10 =
            verify_transaction_state_dependent_at_height(&tx, &settings, &snapshot, 10, None, &[]);
        assert_ne!(result_10, VerifyResult::InvalidAttribute);
    }

    #[test]
    fn notary_assisted_defers_witness_scope_none_check_to_witness_verification() {
        use crate::NativeContract as _;
        use neo_primitives::WitnessScope;
        use neo_protocol::payloads::{NotaryAssisted, Signer, TransactionAttribute};

        let mut settings = ProtocolSettings::default();
        settings
            .hardforks
            .insert(neo_protocol::Hardfork::HfEchidna, 0);
        let notary_hash = crate::Notary::new().hash();
        let user = UInt160::from([0x11; 20]);
        let snapshot = PersistenceDataCache::new(true);

        // 1. Notary as sender with 2 signers passes NotaryAssisted attribute verify
        // even when Notary carries non-NONE scope (C# NotaryAssisted.Verify defers
        // WitnessScope.None enforcement to Notary.Verify during witness verification).
        let mut tx = Transaction::new();
        tx.set_valid_until_block(10);
        tx.set_network_fee(100);
        tx.set_signers(vec![
            Signer::new(notary_hash, WitnessScope::CALLED_BY_ENTRY),
            Signer::new(user, WitnessScope::NONE),
        ]);
        tx.set_attributes(vec![TransactionAttribute::NotaryAssisted(
            NotaryAssisted::new(1),
        )]);
        tx.set_script(vec![OpCode::RET.byte()]);
        tx.set_witnesses(vec![Witness::empty(), Witness::empty()]);
        assert!(
            crate::ledger::validation::attribute::verify_attribute_at_height(
                &tx.attributes()[0],
                &settings,
                &snapshot,
                &tx,
                0,
            ),
            "NotaryAssisted attribute check must match C# and not reject non-NONE Notary scope early"
        );
        // Unfunded tx fails fee check with InsufficientFunds rather than InvalidAttribute.
        let result =
            verify_transaction_state_dependent_at_height(&tx, &settings, &snapshot, 0, None, &[]);
        assert_eq!(result, VerifyResult::InsufficientFunds);

        // 2. Non-Notary sender with Notary co-signer and non-NONE scope also passes attribute check.
        tx.set_signers(vec![
            Signer::new(user, WitnessScope::NONE),
            Signer::new(notary_hash, WitnessScope::GLOBAL),
        ]);
        assert!(
            crate::ledger::validation::attribute::verify_attribute_at_height(
                &tx.attributes()[0],
                &settings,
                &snapshot,
                &tx,
                0,
            ),
            "Notary co-signer scope is checked in Notary.Verify, not NotaryAssisted.Verify"
        );

        // 3. WitnessScope::NONE on Notary payer (both sender and co-signer) -> accepted.
        tx.set_signers(vec![
            Signer::new(notary_hash, WitnessScope::NONE),
            Signer::new(user, WitnessScope::CALLED_BY_ENTRY),
        ]);
        assert!(
            crate::ledger::validation::attribute::verify_attribute_at_height(
                &tx.attributes()[0],
                &settings,
                &snapshot,
                &tx,
                0,
            )
        );
    }
}
