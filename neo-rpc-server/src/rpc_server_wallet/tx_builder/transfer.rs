use super::emit_transfer;
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::{
    GasToken, LedgerContract, NativeContract, PolicyContract, composition::default_native_services,
};
use neo_primitives::{CallFlags, TriggerType, UInt160, Verifiable, WitnessScope};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Transaction, TransactionAttribute};
use neo_protocol::signer::Signer;
use neo_storage::persistence::PersistenceDataCache;
use neo_vm::{OpCode, ScriptBuilder, VmState};
use neo_wallets::{TransferOutput, Wallet, WalletError};
use num_bigint::{BigInt, Sign};
use std::sync::Arc;

/// Builds a NEP-17 transfer transaction matching the C# wallet implementation.
///
/// # Errors
///
/// Returns [`WalletError`] when accounts lack funds or the transaction cannot
/// be assembled / priced.
pub fn make_transfer_transaction(
    wallet: &dyn Wallet,
    snapshot: &PersistenceDataCache,
    outputs: &[TransferOutput],
    from: Option<UInt160>,
    cosigners: Option<&[Signer]>,
    settings: &ProtocolSettings,
    persisting_block: Option<&neo_protocol::block::Block>,
    max_gas: i64,
) -> Result<Transaction, WalletError> {
    let accounts = signing_accounts(wallet, from)?;

    let mut cosigner_map: std::collections::HashMap<UInt160, Signer> =
        cosigners.map_or_default(|list| list.iter().cloned().map(|s| (s.account, s)).collect());

    let mut script_builder = ScriptBuilder::new();
    let mut balances_gas: Option<Vec<(UInt160, BigInt)>> = None;

    // Group outputs by asset id
    let mut grouped: std::collections::HashMap<UInt160, Vec<&TransferOutput>> =
        std::collections::HashMap::new();
    for output in outputs {
        grouped.entry(output.asset_id).or_default().push(output);
    }

    let fallback_block = persisting_block
        .is_none()
        .then(|| {
            crate::tokens_tracker::trackers::tracker_base::BalanceContext::new(snapshot)
                .block(settings)
                .cloned()
        })
        .flatten();
    let persisting_block = persisting_block.or(fallback_block.as_ref());

    for (asset_id, group) in grouped {
        let mut balances: Vec<(UInt160, BigInt)> = Vec::new();
        for account in &accounts {
            let mut inner = ScriptBuilder::new();
            inner.emit_push(account.as_byte_slice());
            inner.emit_push_int(1);
            inner.emit_opcode(OpCode::PACK);
            inner.emit_push_int(CallFlags::READ_ONLY.bits() as i64);
            inner.emit_push("balanceOf".as_bytes());
            inner.emit_push(asset_id.as_byte_slice());
            inner
                .emit_syscall("System.Contract.Call")
                .map_err(|e| WalletError::Other(e.to_string()))?;

            let mut engine = ApplicationEngine::new(
                TriggerType::Application,
                None,
                Arc::new(snapshot.clone_cache()),
                persisting_block.cloned(),
                settings.clone(),
                max_gas,
                None,
                default_native_services(),
            )
            .map_err(|e| WalletError::Other(e.to_string()))?;
            engine.set_execution_deadline(Some(
                std::time::Instant::now() + crate::session::DEFAULT_RPC_VM_TIMEOUT,
            ));
            engine
                .load_script(inner.to_array(), CallFlags::READ_ONLY, None)
                .map_err(|e| WalletError::Other(e.to_string()))?;
            engine
                .execute()
                .map_err(|e| WalletError::Other(e.to_string()))?;
            if let Ok(value) = engine
                .result_stack()
                .peek(0)
                .map_err(|e| WalletError::Other(e.to_string()))
                .and_then(|item| item.as_int().map_err(|e| WalletError::Other(e.to_string())))
                && value.sign() == Sign::Plus
            {
                balances.push((*account, value));
            }
        }

        let required: BigInt = group
            .iter()
            .map(|o| o.value.value().clone())
            .fold(BigInt::from(0), |acc, v| acc + v);
        let available: BigInt = balances
            .iter()
            .map(|(_, v)| v.clone())
            .fold(BigInt::from(0), |acc, v| acc + v);
        if available < required {
            return Err(WalletError::InsufficientFunds);
        }

        for output in group {
            balances.sort_by(|a, b| a.1.cmp(&b.1));
            let payments = find_paying_accounts(&mut balances, output.value.value());
            for (account, value) in payments {
                if let Some(signer) = cosigner_map.get_mut(&account) {
                    if signer.scopes != WitnessScope::GLOBAL {
                        signer.scopes |= WitnessScope::CALLED_BY_ENTRY;
                    }
                } else {
                    cosigner_map
                        .insert(account, Signer::new(account, WitnessScope::CALLED_BY_ENTRY));
                }
                emit_transfer(
                    &mut script_builder,
                    &output.asset_id,
                    &account,
                    &output.script_hash,
                    &value,
                    output.data.as_deref(),
                )?;
            }
        }

        if asset_id == GasToken::new().hash() {
            balances_gas = Some(balances);
        }
    }

    let balances_gas = balances_gas.unwrap_or_else(|| positive_gas_balances(snapshot, &accounts));
    let candidates: Vec<_> = match from {
        Some(sender_hash) => {
            let Some(entry) = balances_gas.into_iter().find(|(a, _)| *a == sender_hash) else {
                return Err(WalletError::InsufficientFunds);
            };
            vec![entry]
        }
        None => balances_gas,
    };
    if candidates.is_empty() {
        return Err(WalletError::InsufficientFunds);
    }

    let valid_until = max_valid_until_block(snapshot, settings)?;
    let script = script_builder.to_array();
    let cosigners: Vec<Signer> = cosigner_map.into_values().collect();

    for (fee_payer, gas_balance) in candidates {
        let mut tx = Transaction::new();
        tx.set_nonce(neo_primitives::random::random_u32());
        tx.set_script(script.clone());
        tx.set_valid_until_block(valid_until);
        tx.set_signers(reorder_signers(fee_payer, cosigners.clone()));

        price_transaction(
            &mut tx,
            wallet,
            snapshot,
            settings,
            persisting_block,
            max_gas,
        )?;

        if covers_fees(&gas_balance, &tx) {
            return Ok(tx);
        }
    }

    Err(WalletError::InsufficientFunds)
}

/// Builds a smart-contract invocation transaction matching the C# wallet implementation.
///
/// # Errors
///
/// Returns [`WalletError`] when accounts lack funds or the transaction cannot
/// be assembled / priced.
pub fn make_transaction(
    wallet: &dyn Wallet,
    snapshot: &PersistenceDataCache,
    script: &[u8],
    sender: Option<UInt160>,
    cosigners: Option<&[Signer]>,
    attributes: Option<&[TransactionAttribute]>,
    settings: &ProtocolSettings,
    persisting_block: Option<&neo_protocol::block::Block>,
    max_gas: i64,
) -> Result<Transaction, WalletError> {
    let accounts = signing_accounts(wallet, sender)?;
    let balances_gas = positive_gas_balances(snapshot, &accounts);

    if balances_gas.is_empty() {
        return Err(WalletError::InsufficientFunds);
    }

    let valid_until = max_valid_until_block(snapshot, settings)?;

    let attributes = attributes.unwrap_or(&[]);
    let cosigners = cosigners.unwrap_or(&[]);

    let fallback_block = persisting_block
        .is_none()
        .then(|| {
            crate::tokens_tracker::trackers::tracker_base::BalanceContext::new(snapshot)
                .block(settings)
                .cloned()
        })
        .flatten();
    let persisting_block = persisting_block.or(fallback_block.as_ref());

    for (account, balance) in balances_gas {
        let mut tx = Transaction::new();
        tx.set_nonce(neo_primitives::random::random_u32());
        tx.set_script(script.to_vec());
        tx.set_valid_until_block(valid_until);
        tx.set_signers(reorder_signers(account, cosigners.to_vec()));
        tx.set_attributes(attributes.to_vec());

        price_transaction(
            &mut tx,
            wallet,
            snapshot,
            settings,
            persisting_block,
            max_gas,
        )?;

        if covers_fees(&balance, &tx) {
            return Ok(tx);
        }
    }

    Err(WalletError::InsufficientFunds)
}

/// Accounts allowed to sign and pay for a new transaction: the explicit sender,
/// or every unlocked non-watch-only account (C# `GetAccounts().Where(p => !p.Lock && !p.WatchOnly)`).
pub(super) fn signing_accounts(
    wallet: &dyn Wallet,
    sender: Option<UInt160>,
) -> Result<Vec<UInt160>, WalletError> {
    let accounts: Vec<UInt160> = if let Some(sender) = sender {
        vec![sender]
    } else {
        wallet
            .get_accounts()
            .into_iter()
            .filter(|a| !a.is_locked() && a.contract().is_some())
            .map(|a| a.script_hash())
            .collect()
    };
    if accounts.is_empty() {
        return Err(WalletError::InsufficientFunds);
    }
    Ok(accounts)
}

/// Accounts holding a positive GAS balance, in the given order.
fn positive_gas_balances(
    snapshot: &PersistenceDataCache,
    accounts: &[UInt160],
) -> Vec<(UInt160, BigInt)> {
    let gas = GasToken::new();
    accounts
        .iter()
        .filter_map(|account| {
            let balance = gas.balance_of_snapshot(snapshot, account).ok()?;
            (balance.sign() == Sign::Plus).then_some((*account, balance))
        })
        .collect()
}

/// Highest `ValidUntilBlock` a transaction built at the current height may carry.
fn max_valid_until_block(
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
) -> Result<u32, WalletError> {
    let current_height = LedgerContract::new()
        .current_index(snapshot)
        .map_err(|e| WalletError::Other(e.to_string()))?;
    Ok(current_height.saturating_add(
        PolicyContract::new()
            .get_max_valid_until_block_increment_snapshot(snapshot, settings)
            .unwrap_or(settings.max_valid_until_block_increment),
    ))
}

/// Runs the transaction script in a fresh engine to measure its system fee and
/// prices its witnesses, storing both fees on `tx` (C# `Wallet.MakeTransaction`).
fn price_transaction(
    tx: &mut Transaction,
    wallet: &dyn Wallet,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
    persisting_block: Option<&neo_protocol::block::Block>,
    max_gas: i64,
) -> Result<(), WalletError> {
    price_transaction_with_timeout(
        tx,
        wallet,
        snapshot,
        settings,
        persisting_block,
        max_gas,
        crate::session::DEFAULT_RPC_VM_TIMEOUT,
    )
}

fn price_transaction_with_timeout(
    tx: &mut Transaction,
    wallet: &dyn Wallet,
    snapshot: &PersistenceDataCache,
    settings: &ProtocolSettings,
    persisting_block: Option<&neo_protocol::block::Block>,
    max_gas: i64,
    timeout: std::time::Duration,
) -> Result<(), WalletError> {
    let creation_failed = WalletError::TransactionCreationFailed;
    let fallback_block = persisting_block
        .is_none()
        .then(|| {
            crate::tokens_tracker::trackers::tracker_base::BalanceContext::new(snapshot)
                .block(settings)
                .cloned()
        })
        .flatten();
    let persisting_block = persisting_block.or(fallback_block.as_ref());
    let script_container: Arc<dyn Verifiable> = Arc::new(tx.clone());
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(script_container),
        Arc::new(snapshot.clone_cache()),
        persisting_block.cloned(),
        settings.clone(),
        max_gas,
        None,
        default_native_services(),
    )
    .map_err(|e| creation_failed(e.to_string()))?;
    engine.set_execution_deadline(Some(std::time::Instant::now() + timeout));
    engine
        .load_script(tx.script().to_vec(), CallFlags::ALL, None)
        .map_err(|e| creation_failed(e.to_string()))?;
    engine
        .execute()
        .map_err(|e| creation_failed(e.to_string()))?;
    if engine.state() == VmState::FAULT {
        return Err(creation_failed(
            "Smart contract execution failed.".to_string(),
        ));
    }
    tx.set_system_fee(engine.fee_consumed());

    let network_fee =
        super::calculate_network_fee_with_wallet(tx, snapshot, settings, Some(wallet), max_gas)
            .map_err(WalletError::TransactionCreationFailed)?;
    tx.set_network_fee(network_fee);
    Ok(())
}

/// Whether a GAS balance pays for both fees of the priced transaction.
fn covers_fees(gas_balance: &BigInt, tx: &Transaction) -> bool {
    let total_fee = BigInt::from(tx.system_fee()) + BigInt::from(tx.network_fee());
    *gas_balance >= total_fee
}

/// Finds paying accounts for a required amount (C# `FindPayingAccounts`).
pub(super) fn find_paying_accounts(
    ordered_accounts: &mut Vec<(UInt160, BigInt)>,
    amount: &BigInt,
) -> Vec<(UInt160, BigInt)> {
    let mut result = Vec::new();
    let mut remaining = amount.clone();
    let sum_balance: BigInt = ordered_accounts
        .iter()
        .map(|(_, v)| v.clone())
        .fold(BigInt::from(0), |acc, v| acc + v);

    if sum_balance == *amount {
        result.append(ordered_accounts);
        return result;
    }

    for i in 0..ordered_accounts.len() {
        if ordered_accounts[i].1 < remaining {
            continue;
        }
        if ordered_accounts[i].1 == remaining {
            result.push(ordered_accounts.remove(i));
        } else {
            let (account, value) = &ordered_accounts[i];
            result.push((*account, remaining.clone()));
            ordered_accounts[i].1 = value - remaining.clone();
        }
        return result;
    }

    let mut idx = ordered_accounts.len();
    while idx > 0 {
        idx -= 1;
        let (account, value) = ordered_accounts[idx].clone();
        if value <= remaining {
            result.push((account, value.clone()));
            remaining -= value;
            ordered_accounts.remove(idx);
            if remaining.sign() != Sign::Plus {
                return result;
            }
        } else {
            break;
        }
    }

    if remaining.sign() == Sign::Plus {
        for i in 0..ordered_accounts.len() {
            if ordered_accounts[i].1 < remaining {
                continue;
            }
            if ordered_accounts[i].1 == remaining {
                result.push(ordered_accounts.remove(i));
            } else {
                let (account, value) = &ordered_accounts[i];
                result.push((*account, remaining.clone()));
                ordered_accounts[i].1 = value - remaining.clone();
            }
            break;
        }
    }

    result
}

fn reorder_signers(sender: UInt160, mut signers: Vec<Signer>) -> Vec<Signer> {
    if let Some(pos) = signers.iter().position(|s| s.account == sender) {
        if pos != 0 {
            let signer = signers.remove(pos);
            signers.insert(0, signer);
        }
        signers
    } else {
        let mut list = Vec::with_capacity(signers.len() + 1);
        list.push(Signer::new(sender, WitnessScope::NONE));
        list.extend(signers);
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_system;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn price_tx_uses_dummy_block_and_enforces_deadline() {
        let system = test_system();
        let store = system.try_read_snapshot().expect("snapshot");
        let snapshot = store.data_cache();
        let settings = system.settings();
        let wallet = neo_wallets::nep6::Nep6Wallet::create(
            Some("mem".to_string()),
            None,
            Arc::new(settings.clone()),
        );
        wallet.unlock("pw").expect("unlock");
        let acct = wallet.create_account(&[0x01; 32]).expect("account");
        let mut script = ScriptBuilder::new();
        script.emit_syscall("System.Runtime.GetTime").expect("time");
        script.emit_opcode(OpCode::DROP);
        script.emit_opcode(OpCode::RET);

        let mut tx = Transaction::new();
        tx.set_script(script.to_array());
        tx.set_valid_until_block(100);
        tx.set_signers(vec![Signer::new(acct.script_hash(), WitnessScope::NONE)]);

        let ok = price_transaction_with_timeout(
            &mut tx,
            &wallet,
            snapshot,
            settings,
            None,
            10_000_000,
            std::time::Duration::from_secs(5),
        );
        assert!(ok.is_ok(), "expected GetTime to succeed: {ok:?}");
        assert!(tx.system_fee() > 0);

        let timed_out = price_transaction_with_timeout(
            &mut tx,
            &wallet,
            snapshot,
            settings,
            None,
            10_000_000,
            std::time::Duration::ZERO,
        );
        assert!(
            matches!(timed_out, Err(WalletError::TransactionCreationFailed(_))),
            "expected deadline timeout error, got {timed_out:?}"
        );
    }
}
