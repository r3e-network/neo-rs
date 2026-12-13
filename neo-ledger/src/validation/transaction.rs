use super::attribute::{attribute_network_fee, verify_attribute_at_height};
use super::transaction_context::TransactionVerificationContext;
use super::transaction_witness::{
    StandardWitnessVerification, classify_standard_witness, verify_standard_witness,
    verify_transaction_witness,
};
use neo_codec::Serializable;
use neo_native_contracts::{LedgerContract, PolicyContract};
use neo_primitives::VerifyResult;
use neo_protocol::hardfork::Hardfork;
use neo_protocol::payloads::transaction::MAX_TRANSACTION_SIZE;
use neo_protocol::payloads::{Transaction, TransactionAttributeType};
use neo_protocol::protocol_settings::ProtocolSettings;
use neo_protocol::signing_data;
use neo_smart_contract::error::{CoreError, CoreResult};
use neo_smart_contract::helper::Helper;
use neo_storage::persistence::PersistenceDataCache;

/// Computes the canonical network-prefixed signing payload for `transaction`.
pub fn transaction_sign_data(transaction: &Transaction, network: u32) -> CoreResult<Vec<u8>> {
    signing_data::get_sign_data_vec(transaction, network)
        .map_err(|error| CoreError::invalid_operation(error.to_string()))
}

/// Computes the transaction sign data, warning and reporting `None` on
/// failure — the shared failure surface of both verification paths.
fn transaction_sign_data_or_invalid(transaction: &Transaction, network: u32) -> Option<Vec<u8>> {
    match transaction_sign_data(transaction, network) {
        Ok(data) => Some(data),
        Err(error) => {
            tracing::warn!("Failed to get transaction sign data: {error:?}");
            None
        }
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
    let result = verify_transaction_state_independent(transaction, settings);
    if result != VerifyResult::Succeed {
        return result;
    }
    verify_transaction_state_dependent_preverified(
        transaction,
        settings,
        snapshot,
        context,
        conflicts_list,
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
    let height = LedgerContract::new().current_index(snapshot).unwrap_or(0);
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
    let height = LedgerContract::new().current_index(snapshot).unwrap_or(0);
    verify_transaction_state_dependent_inner(
        transaction,
        settings,
        snapshot,
        height,
        context,
        conflicts_list.iter(),
        false,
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
    let height = LedgerContract::new().current_index(snapshot).unwrap_or(0);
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
    let height = LedgerContract::new().current_index(snapshot).unwrap_or(0);
    verify_transaction_state_dependent_inner(
        transaction,
        settings,
        snapshot,
        height,
        context,
        conflicts_list.iter().copied(),
        false,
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
    let policy = PolicyContract::new();
    let max_increment = policy
        .get_max_valid_until_block_increment_snapshot(snapshot, settings)
        .unwrap_or(settings.max_valid_until_block_increment);
    if transaction.valid_until_block() <= height {
        return VerifyResult::Expired;
    }
    if transaction.valid_until_block() > height.saturating_add(max_increment) {
        return VerifyResult::NotYetValid;
    }
    let hashes = transaction.signer_accounts();
    if hashes.len() != transaction.witnesses().len() {
        return VerifyResult::Invalid;
    }
    let ledger_contract = LedgerContract::new();
    let Ok(tx_hash) = transaction.try_hash() else {
        return VerifyResult::Invalid;
    };
    if ledger_contract
        .contains_transaction(snapshot, &tx_hash)
        .unwrap_or(false)
    {
        return VerifyResult::AlreadyExists;
    }
    let max_traceable_blocks = PolicyContract::get_max_traceable_blocks_snapshot(snapshot)
        .unwrap_or(settings.max_traceable_blocks);
    if ledger_contract
        .contains_conflict_hash(snapshot, &tx_hash, &hashes, max_traceable_blocks)
        .unwrap_or(false)
    {
        return VerifyResult::HasConflicts;
    }
    for hash in &hashes {
        if policy.is_blocked_snapshot(snapshot, hash).unwrap_or(false) {
            return VerifyResult::PolicyFail;
        }
    }
    if let Some(ctx) = context
        && !ctx.check_transaction(transaction, conflicts_list, snapshot)
    {
        return VerifyResult::InsufficientFunds;
    }
    let mut attributes_fee = 0i64;
    for attribute in transaction.attributes() {
        if attribute.type_id() == TransactionAttributeType::NotaryAssisted
            && !settings.is_hardfork_enabled(Hardfork::HfEchidna, height)
        {
            return VerifyResult::InvalidAttribute;
        }
        if !verify_attribute_at_height(attribute, settings, snapshot, transaction, height) {
            return VerifyResult::InvalidAttribute;
        }
        attributes_fee =
            attributes_fee.saturating_add(attribute_network_fee(attribute, snapshot, transaction));
    }
    let fee_per_byte = policy
        .get_fee_per_byte_snapshot(snapshot)
        .unwrap_or(PolicyContract::DEFAULT_FEE_PER_BYTE as i64);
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
    let exec_fee_factor = policy
        .get_exec_fee_factor_with_decimals_snapshot(snapshot, settings, height)
        .unwrap_or(
            (PolicyContract::DEFAULT_EXEC_FEE_FACTOR
                * neo_smart_contract::application_engine::FEE_FACTOR as u32) as i64,
        );
    let sign_data = if verify_standard_signatures {
        let Some(data) = transaction_sign_data_or_invalid(transaction, settings.network) else {
            return VerifyResult::Invalid;
        };
        Some(data)
    } else {
        None
    };
    for (i, hash) in hashes.iter().enumerate() {
        let witness = &transaction.witnesses()[i];
        let witness_check = match sign_data.as_deref() {
            Some(data) => verify_standard_witness(hash, witness, data),
            None => classify_standard_witness(hash, witness),
        };
        match witness_check {
            // The cost helpers already apply the execution-fee factor
            // (`ApplyExecFeeFactor`); the hardfork gates use the verification
            // index (current height + 1), mirroring `Transaction.Verify`.
            Ok(StandardWitnessVerification::Signature) => {
                net_fee_datoshi = net_fee_datoshi.saturating_sub(Helper::signature_contract_cost(
                    settings,
                    height.saturating_add(1),
                    exec_fee_factor,
                ));
            }
            Ok(StandardWitnessVerification::MultiSignature(parameters)) => {
                net_fee_datoshi =
                    net_fee_datoshi.saturating_sub(Helper::multi_signature_contract_cost(
                        settings,
                        height.saturating_add(1),
                        exec_fee_factor,
                        &parameters,
                    ));
            }
            Ok(StandardWitnessVerification::NonStandard) => {
                let mut fee = 0i64;
                if !verify_transaction_witness(
                    transaction,
                    settings,
                    snapshot,
                    hash,
                    witness,
                    net_fee_datoshi,
                    &mut fee,
                ) {
                    return VerifyResult::Invalid;
                }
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
    if transaction.size() > MAX_TRANSACTION_SIZE {
        return VerifyResult::OverSize;
    }
    if neo_vm::validate_strict_script(transaction.script()).is_err() {
        return VerifyResult::InvalidScript;
    }
    let hashes = transaction.signer_accounts();
    if hashes.len() != transaction.witnesses().len() {
        return VerifyResult::Invalid;
    }
    let Some(sign_data) = transaction_sign_data_or_invalid(transaction, settings.network) else {
        return VerifyResult::Invalid;
    };
    for (i, hash) in hashes.iter().enumerate() {
        let witness = &transaction.witnesses()[i];
        if let Err(result) = verify_standard_witness(hash, witness, &sign_data) {
            return result;
        }
    }
    VerifyResult::Succeed
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::{UInt160, WitnessScope};
    use neo_protocol::payloads::Signer;
    use neo_protocol::witness::Witness;
    use neo_vm::OpCode;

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
        use neo_native_contracts::NativeContract as _;
        let notary_hash = neo_native_contracts::Notary::new().hash();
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
        use neo_native_contracts::NativeContract as _;
        use neo_primitives::WitnessScope;
        use neo_protocol::payloads::{NotaryAssisted, Signer, TransactionAttribute};

        let mut settings = ProtocolSettings::default();
        settings
            .hardforks
            .insert(neo_protocol::Hardfork::HfEchidna, 0);
        let notary_hash = neo_native_contracts::Notary::new().hash();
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
            crate::validation::attribute::verify_attribute_at_height(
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
            crate::validation::attribute::verify_attribute_at_height(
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
        assert!(crate::validation::attribute::verify_attribute_at_height(
            &tx.attributes()[0],
            &settings,
            &snapshot,
            &tx,
            0,
        ));
    }
}
