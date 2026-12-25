use neo_execution::native::NeoToken;
use neo_execution::native::ledger_contract::{LedgerContract, PREFIX_CURRENT_BLOCK};
use neo_storage::StorageKey;
use neo_wallets::helper::Helper as WalletHelper;
use serde_json::{Value, json};

use crate::rpc_error::RpcError;
use crate::rpc_helpers::required_read_address;
use crate::rpc_server::RpcServer;

use super::helpers::internal_error;

pub(super) fn get_unclaimed_gas(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
    let version = server.system().settings().address_version;
    let script_hash = required_read_address(params, 0, "address", version)?;

    let store = server
        .system()
        .try_read_snapshot()
        .map_err(internal_error)?;
    let tip_key = StorageKey::create(LedgerContract::ID, PREFIX_CURRENT_BLOCK);
    let current = store
        .data_cache()
        .with_value_bytes(&tip_key, LedgerContract::decode_current_block_state)
        .ok_or_else(|| internal_error("Ledger current-block pointer is missing"))?
        .map_err(|err| internal_error(err.to_string()))?;
    // C# `RpcServer.SmartContract.GetUnclaimedGas` uses unchecked `uint` addition
    // (`CurrentIndex + 1`); at `u32::MAX` this wraps to `0` (`unclaimed == 0`).
    let height = current.index.wrapping_add(1);
    let neo = NeoToken::new();
    let unclaimed = neo
        .unclaimed_gas(&store, &script_hash, height)
        .map_err(|err| internal_error(err.to_string()))?;
    drop(store);
    let address = WalletHelper::to_address(&script_hash, version);

    Ok(json!({
        "address": address,
        "unclaimed": unclaimed.to_string()
    }))
}
