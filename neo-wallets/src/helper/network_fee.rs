use super::Helper;
use crate::wallet::Wallet;
use neo_codec::serializable::helper::{
    get_var_size, get_var_size_bytes, get_var_size_serializable_slice,
};
use neo_native_contracts::{
    ContractManagement, LedgerContract, PolicyContract,
    composition::default_native_services,
    contract_management::{ContractVerifyMethod, VerifyMethodError},
};
use neo_primitives::{CallFlags, ContractParameterType, TriggerType, UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Transaction;
use neo_protocol::transaction::HEADER_SIZE;
use neo_smart_contract::application_engine::{ApplicationEngine, FEE_FACTOR};
use neo_smart_contract::helper::Helper as ContractHelper;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{OpCode, ScriptBuilder, VmState};
use std::sync::Arc;

const SIGNATURE_INVOCATION_SCRIPT_LENGTH: usize = 2 + 64;

/// Resolves the verification script bytes for an account script hash, if available.
pub type AccountScriptResolver<'a> = dyn Fn(&UInt160) -> Option<Vec<u8>> + 'a;

impl Helper {
    /// Calculates the network fee for the specified transaction, resolving
    /// verification scripts from a wallet when available (C# `CalculateNetworkFee`).
    ///
    /// # Errors
    ///
    /// Returns a human readable error when a witness cannot be priced.
    pub fn calculate_network_fee_with_wallet(
        tx: &Transaction,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        wallet: Option<&dyn Wallet>,
        max_execution_cost: i64,
    ) -> Result<i64, String> {
        match wallet {
            Some(wallet) => {
                let resolver: Box<AccountScriptResolver<'_>> = Box::new(move |hash: &UInt160| {
                    wallet
                        .get_account(hash)
                        .and_then(|account| account.contract().map(|c| c.script.clone()))
                });
                calculate_network_fee_impl(
                    tx,
                    snapshot,
                    settings,
                    Some(resolver.as_ref()),
                    max_execution_cost,
                )
            }
            None => calculate_network_fee_impl(tx, snapshot, settings, None, max_execution_cost),
        }
    }

    /// Calculates the network fee for the specified transaction using an
    /// explicit account-script resolver (C# `CalculateNetworkFee`).
    ///
    /// # Errors
    ///
    /// Returns a human readable error when a witness cannot be priced.
    pub fn calculate_network_fee(
        tx: &Transaction,
        snapshot: &PersistenceDataCache,
        settings: &ProtocolSettings,
        account_script: Option<Box<AccountScriptResolver<'_>>>,
        max_execution_cost: i64,
    ) -> Result<i64, String> {
        calculate_network_fee_impl(
            tx,
            snapshot,
            settings,
            account_script.as_deref(),
            max_execution_cost,
        )
    }
}

fn calculate_network_fee_impl(
    tx: &Transaction,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
    account_script: Option<&AccountScriptResolver<'_>>,
    max_execution_cost: i64,
) -> Result<i64, String> {
    // `Transaction::script_hashes_for_verifying` is exactly its signer accounts
    // (see `neo_ledger::validation::resolver`); use the protocol accessor
    // directly so `neo-wallets` need not depend on `neo-ledger`.
    let hashes = tx.signer_accounts();

    let ledger = LedgerContract::new();
    // v3.11.2 `Wallets.Helper.CalculateNetworkFee`: the factor is read at the
    // current index with full decimals, while the shape-aware cost helpers are
    // gated at the verification index (current index + 1).
    let current_index = ledger.current_index(snapshot).unwrap_or(0);
    let verification_index = current_index.saturating_add(1);
    let policy = PolicyContract::new();
    let exec_fee_factor = policy
        .get_exec_fee_factor_with_decimals_snapshot(snapshot, settings, current_index)
        .unwrap_or((PolicyContract::DEFAULT_EXEC_FEE_FACTOR * FEE_FACTOR as u32) as i64);
    let fee_per_byte = policy
        .get_fee_per_byte_snapshot(snapshot)
        .unwrap_or(PolicyContract::DEFAULT_FEE_PER_BYTE as i64);

    let base_size = HEADER_SIZE
        + get_var_size_serializable_slice(tx.signers())
        + get_var_size_serializable_slice(tx.attributes())
        + get_var_size_bytes(tx.script())
        + get_var_size(hashes.len() as u64);
    let mut size: i64 = base_size as i64;
    let mut network_fee: i64 = 0;
    let mut remaining_execution_cost = max_execution_cost;

    for (index, hash) in hashes.iter().enumerate() {
        let mut invocation_script: Option<Vec<u8>> = None;
        let mut witness_script = account_script.and_then(|resolver| resolver(hash));

        if witness_script.as_ref().is_none_or(Vec::is_empty)
            && let Some(witness) = tx.witnesses().get(index)
        {
            if witness.verification_script().is_empty() {
                if !witness.invocation_script().is_empty() {
                    invocation_script = Some(witness.invocation_script().to_vec());
                }
            } else {
                witness_script = Some(witness.verification_script().to_vec());
            }
        }

        let witness_script = witness_script.unwrap_or_default();

        if witness_script.is_empty() {
            let ContractVerifyMethod { contract, method } = ContractManagement::resolve_verify_method(
                snapshot,
                hash,
            )
            .map_err(|error| match error {
                VerifyMethodError::Lookup(error) => error.to_string(),
                VerifyMethodError::ContractNotFound(hash) => format!(
                    "The smart contract or address {} ({}) is not found. If this is your wallet address and you want to sign a transaction with it, make sure you have opened this wallet.",
                    hash.to_hex_string(),
                    Helper::to_address(&hash, settings.address_version)
                ),
                VerifyMethodError::NoVerifyMethod(hash) => {
                    format!("The smart contract {hash} haven't got verify method")
                }
                VerifyMethodError::NotBoolean(_, _) => {
                    "The verify method doesn't return boolean value.".to_string()
                }
                _ => "Unknown verify method error.".to_string(),
            })?;

            let contract_hash = contract.hash;

            if !method.parameters.is_empty() && invocation_script.as_ref().is_none_or(Vec::is_empty)
            {
                invocation_script = Some(build_placeholder_verify_invocation(
                    method.parameters.iter().map(|param| param.param_type),
                ));
            }

            let invocation_script = invocation_script.unwrap_or_default();
            let has_invocation_script = !invocation_script.is_empty();
            let added_size = i64::try_from(
                get_var_size_bytes(&[]).saturating_add(get_var_size_bytes(&invocation_script)),
            )
            .map_err(|_| "Transaction size overflowed i64".to_string())?;
            size = size
                .checked_add(added_size)
                .ok_or_else(|| "Transaction size overflowed i64".to_string())?;

            let snapshot_clone = Arc::new(snapshot.clone_cache());
            let mut engine = ApplicationEngine::new(
                TriggerType::Verification,
                Some(Arc::new(tx.clone())),
                snapshot_clone,
                None,
                settings.clone(),
                remaining_execution_cost,
                None,
                default_native_services(),
            )
            .map_err(|e| e.to_string())?;

            engine
                .load_contract_method(contract, method, CallFlags::READ_ONLY)
                .map_err(|e| e.to_string())?;

            if has_invocation_script {
                engine
                    .load_script(invocation_script, CallFlags::NONE, None)
                    .map_err(|e| e.to_string())?;
            }

            let vm_state = engine.execute_allow_fault();
            if vm_state == VmState::HALT {
                if engine.result_stack().len() != 1 {
                    return Err(format!(
                        "Smart contract {contract_hash} verification fault."
                    ));
                }
                let result_item = engine.result_stack().peek(0).map_err(|e| e.to_string())?;
                result_item
                    .as_bool()
                    .map_err(|_| format!("Smart contract {contract_hash} verification fault."))?;
            }

            remaining_execution_cost = remaining_execution_cost
                .checked_sub(engine.fee_consumed())
                .filter(|&remaining| remaining > 0)
                .ok_or_else(|| "Insufficient GAS.".to_string())?;
            network_fee = network_fee.saturating_add(engine.fee_consumed());
            continue;
        }

        if ContractHelper::is_signature_contract(&witness_script) {
            size = size.saturating_add(
                (get_var_size(SIGNATURE_INVOCATION_SCRIPT_LENGTH as u64)
                    + SIGNATURE_INVOCATION_SCRIPT_LENGTH
                    + get_var_size_bytes(&witness_script)) as i64,
            );
            let sig_cost = ContractHelper::signature_contract_cost(
                settings,
                verification_index,
                exec_fee_factor,
            );
            network_fee = network_fee.saturating_add(sig_cost);
        } else if let Some((parameters, _keys)) =
            ContractHelper::parse_multi_sig_contract_full(&witness_script)
        {
            let invocation_len =
                SIGNATURE_INVOCATION_SCRIPT_LENGTH.saturating_mul(parameters.m as usize);
            size = size.saturating_add(
                (get_var_size(invocation_len as u64)
                    + invocation_len
                    + get_var_size_bytes(&witness_script)) as i64,
            );
            let multisig_cost = ContractHelper::multi_signature_contract_cost(
                settings,
                verification_index,
                exec_fee_factor,
                &parameters,
            );
            network_fee = network_fee.saturating_add(multisig_cost);
        }
    }

    network_fee = network_fee.saturating_add(size.saturating_mul(fee_per_byte));
    for attribute in tx.attributes() {
        // The attribute-fee policy is owned by `neo-native-contracts`, so fee
        // estimation charges exactly what `neo-ledger` validation enforces.
        network_fee = network_fee.saturating_add(neo_native_contracts::attribute_network_fee(
            attribute, snapshot, tx,
        ));
    }

    Ok(network_fee)
}

pub(super) fn build_placeholder_verify_invocation<I>(param_types: I) -> Vec<u8>
where
    I: IntoIterator<Item = ContractParameterType>,
    I::IntoIter: DoubleEndedIterator,
{
    let mut builder = ScriptBuilder::new();
    for param_type in param_types.into_iter().rev() {
        match param_type {
            ContractParameterType::Any
            | ContractParameterType::Signature
            | ContractParameterType::String
            | ContractParameterType::ByteArray => {
                builder.emit_push(&[0u8; 64]);
            }
            ContractParameterType::Boolean => {
                builder.emit_push_bool(true);
            }
            ContractParameterType::Integer => {
                builder.emit_instruction(OpCode::PUSHINT256, &[0u8; 32]);
            }
            ContractParameterType::Hash160 => {
                builder.emit_push(&[0u8; UInt160::LENGTH]);
            }
            ContractParameterType::Hash256 => {
                builder.emit_push(&[0u8; UInt256::LENGTH]);
            }
            ContractParameterType::PublicKey => {
                builder.emit_push(&[0u8; 33]);
            }
            ContractParameterType::Array => {
                builder.emit_opcode(OpCode::NEWARRAY0);
            }
            ContractParameterType::Map => {
                builder.emit_opcode(OpCode::NEWMAP);
            }
            _ => {}
        }
    }
    builder.to_array()
}
