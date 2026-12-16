//! Batched pre-execution storage warming for speculative parallel blocks.
//!
//! Fetches sender GAS balance accounts and fast-path contract/account keys in
//! one batched `multi_get` into `context.base_snapshot` before Wave 0 worker
//! threads fork their overlays, eliminating serialized store misses across
//! parallel transactions.

use neo_ledger::persistence::TransactionLoopContext;
use neo_native_contracts::{ContractManagement, GasToken, NeoToken, PREFIX_ACCOUNT};
use neo_primitives::UInt160;
use neo_smart_contract::application_engine::execution_strategy::parse_fast_path_candidate;
use neo_storage::StorageKey;
use std::collections::HashSet;

const PREFIX_CONTRACT: u8 = 8;

/// Pre-warms likely-read storage keys for a multi-transaction block into `context.base_snapshot`.
pub(super) fn prewarm_block_snapshot(context: &TransactionLoopContext<'_>) {
    let transactions = &context.block.transactions;
    if transactions.len() < 4 || !context.base_snapshot.has_backing_store() {
        return;
    }

    let mgmt_id = ContractManagement::ID;
    let gas_id = GasToken::ID;
    let neo_id = NeoToken::ID;
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();

    let mut seen: HashSet<StorageKey> = HashSet::with_capacity(transactions.len() * 2);
    let mut push_uncached = |key: StorageKey| {
        if !context.base_snapshot.contains_cached(&key) {
            seen.insert(key);
        }
    };

    for tx in transactions {
        if let Some(sender) = tx.sender() {
            push_uncached(StorageKey::create_with_uint160(
                gas_id,
                PREFIX_ACCOUNT,
                &sender,
            ));
        }

        if let Some(params) = parse_fast_path_candidate(tx.script())
            && let Ok(contract_hash) = UInt160::from_bytes(params.contract_hash_bytes())
        {
            if contract_hash == gas_hash || contract_hash == neo_hash {
                let token_id = if contract_hash == gas_hash {
                    gas_id
                } else {
                    neo_id
                };
                if let Ok(from) = UInt160::from_bytes(params.from_bytes()) {
                    push_uncached(StorageKey::create_with_uint160(
                        token_id,
                        PREFIX_ACCOUNT,
                        &from,
                    ));
                }
                if let Ok(to) = UInt160::from_bytes(params.to_bytes()) {
                    push_uncached(StorageKey::create_with_uint160(
                        token_id,
                        PREFIX_ACCOUNT,
                        &to,
                    ));
                }
            } else {
                push_uncached(StorageKey::create_with_uint160(
                    mgmt_id,
                    PREFIX_CONTRACT,
                    &contract_hash,
                ));
            }
        }
    }

    if seen.is_empty() {
        return;
    }
    let keys: Vec<StorageKey> = seen.into_iter().collect();
    context.base_snapshot.prewarm_keys(&keys);
}
