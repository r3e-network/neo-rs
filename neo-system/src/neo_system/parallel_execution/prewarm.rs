//! Batched pre-execution storage warming for speculative parallel blocks.
//!
//! Fetches sender GAS balance accounts and fast-path contract/account keys in
//! one batched `multi_get` into `context.base_snapshot` before Wave 0 worker
//! threads fork their overlays, eliminating serialized store misses across
//! parallel transactions.

use neo_execution::application_engine::execution_strategy::parse_relaxed_fast_path_candidate;
use neo_execution::ledger::persistence::TransactionLoopContext;
use neo_execution::{ContractManagement, GasToken, NeoToken, PREFIX_ACCOUNT};
use neo_primitives::UInt160;
use neo_storage::StorageKey;
use rustc_hash::FxHashSet;

const PREFIX_CONTRACT: u8 = 8;

/// Pre-warms likely-read storage keys for a multi-transaction block into `context.base_snapshot`.
pub(super) fn prewarm_block_snapshot(context: &TransactionLoopContext<'_>) {
    let transactions = &context.block.transactions;
    if transactions.len() < 4
        || !context.base_snapshot.has_backing_store()
        || !context.base_snapshot.benefits_from_prewarm()
    {
        return;
    }

    let mgmt_id = ContractManagement::ID;
    let gas_id = GasToken::ID;
    let neo_id = NeoToken::ID;
    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let cache_view = context.base_snapshot.pinned_view_for_contract(mgmt_id);

    let mut seen: FxHashSet<StorageKey> =
        FxHashSet::with_capacity_and_hasher(transactions.len() * 2, Default::default());
    let native_cache = cache_view.map(|view| {
        let mut cache = context.native_cache.lock();
        cache.for_view(view);
        cache
    });

    for tx in transactions {
        let sender = tx.sender();
        if let Some(sender) = sender {
            seen.insert(StorageKey::create_with_uint160(
                gas_id,
                PREFIX_ACCOUNT,
                &sender,
            ));
        }

        if let Some(params) = parse_relaxed_fast_path_candidate(tx.script())
            && let Ok(contract_hash) = UInt160::from_bytes(params.contract_hash_bytes())
        {
            if contract_hash == gas_hash || contract_hash == neo_hash {
                let token_id = if contract_hash == gas_hash {
                    gas_id
                } else {
                    neo_id
                };
                if let Ok(from) = UInt160::from_bytes(params.from_bytes())
                    && !(token_id == gas_id && sender == Some(from))
                {
                    seen.insert(StorageKey::create_with_uint160(
                        token_id,
                        PREFIX_ACCOUNT,
                        &from,
                    ));
                }
                if let Ok(to) = UInt160::from_bytes(params.to_bytes()) {
                    seen.insert(StorageKey::create_with_uint160(
                        token_id,
                        PREFIX_ACCOUNT,
                        &to,
                    ));
                    // Only pre-warm recipient contract-presence if not already answered by
                    // `native_cache.contract_presence_cached`, avoiding 32 wasted RocksDB misses.
                    let presence_cached = native_cache
                        .as_ref()
                        .is_some_and(|cache| cache.contract_presence_cached(&to).is_some());
                    if !presence_cached {
                        seen.insert(StorageKey::create_with_uint160(
                            mgmt_id,
                            PREFIX_CONTRACT,
                            &to,
                        ));
                    }
                }
            } else {
                let presence_cached = native_cache
                    .as_ref()
                    .is_some_and(|cache| cache.contract_presence_cached(&contract_hash).is_some());
                if !presence_cached {
                    seen.insert(StorageKey::create_with_uint160(
                        mgmt_id,
                        PREFIX_CONTRACT,
                        &contract_hash,
                    ));
                }
            }
        } else {
            for target in super::dag_partition::scan_static_contract_calls_for_tx(tx) {
                let presence_cached = native_cache
                    .as_ref()
                    .is_some_and(|cache| cache.contract_presence_cached(&target).is_some());
                if !presence_cached {
                    seen.insert(StorageKey::create_with_uint160(
                        mgmt_id,
                        PREFIX_CONTRACT,
                        &target,
                    ));
                }
            }
        }
    }
    drop(native_cache);

    if seen.is_empty() {
        return;
    }
    let keys: Vec<StorageKey> = seen.into_iter().collect();
    context.base_snapshot.prewarm_keys(&keys);
}
