use crate::rpc_error::RpcError;
use crate::rpc_exception::RpcException;
use crate::rpc_helpers::internal_error;
use crate::rpc_server::{RpcHandler, RpcServer};
use crate::tokens_tracker::trackers::tracker_base::TrackerBase;
use crate::tokens_tracker::{Nep11BalanceKey, Nep17BalanceKey};
use neo_cryptography::Base64;
use neo_primitives::CallFlags;
use neo_primitives::time_provider::unix_millis;
use neo_smart_contract::application_engine::TEST_MODE_GAS;
use neo_vm::ScriptBuilder;
use neo_vm::StackItem;
use neo_vm::VmState as VMState;
use neo_wallets::helper::Helper as WalletHelper;
use serde_json::{Map, Value, json};

mod helpers;
#[cfg(test)]
mod tests;

use helpers::*;

/// RPC handler provider for NEP-11 and NEP-17 token balance and transfer queries.
#[derive(Debug)]
pub struct RpcServerTokensTracker;

const NEP11_PROPERTIES: [&str; 4] = ["name", "description", "image", "tokenURI"];

/// Width of the transfer window when no `starttime` is given: seven days.
const DEFAULT_TRANSFER_WINDOW_MS: u64 = 7 * 24 * 60 * 60 * 1000;

impl RpcServerTokensTracker {
    /// Registers the NEP-11 and NEP-17 token tracker RPC handlers.
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "getnep11balances" => Self::get_nep11_balances,
            "getnep11transfers" => Self::get_nep11_transfers,
            "getnep11properties" => Self::get_nep11_properties,
            "getnep17balances" => Self::get_nep17_balances,
            "getnep17transfers" => Self::get_nep17_transfers,
        ]
    }

    fn get_nep11_balances(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        let (script_hash, assets) = asset_balances::<Nep11BalanceKey>(server, params, NEP_11)?;
        let address_version = server.system().settings().address_version;

        let balance = assets
            .into_iter()
            .map(|asset| {
                let mut row = asset.head;
                row.insert(
                    "tokens".to_string(),
                    Value::Array(asset.entries.into_iter().map(Value::Object).collect()),
                );
                Value::Object(row)
            })
            .collect::<Vec<_>>();

        Ok(json!({
            "address": WalletHelper::to_address(&script_hash, address_version),
            "balance": balance,
        }))
    }

    fn get_nep11_transfers(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        get_transfers(server, params, NEP_11)
    }

    fn get_nep17_balances(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        let (script_hash, assets) = asset_balances::<Nep17BalanceKey>(server, params, NEP_17)?;
        let address_version = server.system().settings().address_version;

        let balance = assets
            .into_iter()
            .map(|mut asset| {
                let mut row = asset.head;
                if let [entry] = asset.entries.as_mut_slice() {
                    row.append(entry);
                }
                Value::Object(row)
            })
            .collect::<Vec<_>>();

        Ok(json!({
            "address": WalletHelper::to_address(&script_hash, address_version),
            "balance": balance,
        }))
    }

    fn get_nep17_transfers(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        get_transfers(server, params, NEP_17)
    }

    fn get_nep11_properties(server: &RpcServer, params: &[Value]) -> Result<Value, RpcException> {
        let service = tracker_service(server)?;
        if !service.settings().enabled_nep11() {
            return Err(RpcException::from(RpcError::method_not_found()));
        }

        let address_version = server.system().settings().address_version;
        let script_hash = parse_address_param(params, 0, "getnep11properties", address_version)?;
        let token_id = parse_token_id_param(params, 1, "getnep11properties")?;

        let mut script = ScriptBuilder::new();
        emit_contract_call_with_arg(
            &mut script,
            &script_hash,
            "properties",
            CallFlags::READ_ONLY,
            &token_id,
        )?;

        let store_cache = server.system().store_cache();
        let snapshot = store_cache.data_cache().clone();
        let engine = TrackerBase::run_script_allow_fault(
            &snapshot,
            None,
            server.system().settings(),
            TEST_MODE_GAS,
            &script.to_array(),
            None,
        )
        .map_err(internal_error)?;

        if engine.state() != VMState::HALT {
            return Ok(Value::Object(Map::new()));
        }

        let map_item = engine
            .result_stack()
            .peek(0)
            .map_err(|err| internal_error(err.to_string()))?
            .clone();
        let map = map_item
            .as_map()
            .map_err(|err| internal_error(err.to_string()))?;

        let mut result = Map::new();
        for (key, value) in map.iter() {
            if matches!(
                value,
                StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
            ) {
                continue;
            }

            let key_bytes = key
                .as_bytes()
                .map_err(|_| internal_error("unexpected null key"))?;
            let key_text =
                String::from_utf8(key_bytes).map_err(|err| internal_error(err.to_string()))?;

            if NEP11_PROPERTIES.iter().any(|prop| *prop == key_text) {
                if matches!(value, StackItem::Null) {
                    result.insert(key_text, Value::Null);
                } else {
                    let value_bytes = value
                        .as_bytes()
                        .map_err(|err| internal_error(err.to_string()))?;
                    let text = String::from_utf8(value_bytes)
                        .map_err(|err| internal_error(err.to_string()))?;
                    result.insert(key_text, Value::String(text));
                }
            } else if matches!(value, StackItem::Null) {
                result.insert(key_text, Value::Null);
            } else {
                let value_bytes = value
                    .as_bytes()
                    .map_err(|err| internal_error(err.to_string()))?;
                let encoded = Base64::encode(value_bytes);
                result.insert(key_text, Value::String(encoded));
            }
        }

        Ok(Value::Object(result))
    }
}

/// `getnep11transfers` and `getnep17transfers`: the newest transfers of an
/// account within a timestamp window, per direction.
fn get_transfers(
    server: &RpcServer,
    params: &[Value],
    standard: TokenStandard,
) -> Result<Value, RpcException> {
    let service = tracker_service(server)?;
    if !(standard.enabled)(service.settings()) || !service.settings().track_history {
        return Err(RpcException::from(RpcError::method_not_found()));
    }

    let address_version = server.system().settings().address_version;
    let script_hash = parse_address_param(
        params,
        0,
        &format!("{}transfers", standard.family),
        address_version,
    )?;

    let now_ms = unix_millis();
    let start = parse_optional_u64_field(params.get(1))?
        .filter(|&ts| ts != 0)
        .unwrap_or_else(|| now_ms.saturating_sub(DEFAULT_TRANSFER_WINDOW_MS));
    let end = parse_optional_u64_field(params.get(2))?
        .filter(|&ts| ts != 0)
        .unwrap_or(now_ms);
    if end < start {
        return Err(RpcException::from(RpcError::invalid_params()));
    }

    let (_, sent_prefix, received_prefix) = (standard.prefixes)();
    let max_results = service.settings().max_results as usize;
    let store = service.store();
    let sent = (standard.transfers)(
        store.as_ref(),
        sent_prefix,
        &script_hash,
        start,
        end,
        address_version,
        max_results,
    )?;
    let received = (standard.transfers)(
        store.as_ref(),
        received_prefix,
        &script_hash,
        start,
        end,
        address_version,
        max_results,
    )?;

    Ok(json!({
        "address": WalletHelper::to_address(&script_hash, address_version),
        "sent": sent,
        "received": received,
    }))
}
