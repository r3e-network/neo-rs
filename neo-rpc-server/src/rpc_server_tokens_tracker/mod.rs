use crate::rpc_error::RpcError;
use crate::rpc_helpers::internal_error;
use crate::rpc_server::{RpcHandler, RpcServer};
use crate::tokens_tracker::trackers::tracker_base::{BalanceContext, TrackerBase};
use crate::tokens_tracker::{Nep11BalanceKey, Nep17BalanceKey};
use neo_cryptography::Base64;
use neo_execution::application_engine::TEST_MODE_GAS;
use neo_primitives::CallFlags;
use neo_primitives::time_provider::unix_millis;
use neo_vm::ScriptBuilder;
use neo_vm::StackItem;
use neo_vm::VmState as VMState;
use neo_wallets::helper::Helper as WalletHelper;
use serde_json::{Map, Value, json};
use std::borrow::Cow;

mod helpers;
#[cfg(test)]
mod tests;

use helpers::*;
pub(crate) use helpers::{
    AssetMetadataCache, NativeTokenDeploymentCache, canonical_native_deployment,
    nep17_balances_batch_snapshot,
};

/// RPC handler provider for NEP-11 and NEP-17 token balance and transfer queries.
#[derive(Debug)]
pub struct RpcServerTokensTracker;

const NEP11_PROPERTIES: [&str; 4] = ["name", "description", "image", "tokenURI"];

/// Width of the transfer window when no `starttime` is given: seven days.
const DEFAULT_TRANSFER_WINDOW_MS: u64 = 7 * 24 * 60 * 60 * 1000;

impl RpcServerTokensTracker {
    /// Registers the NEP-11 and NEP-17 token tracker RPC handlers.
    pub fn register_handlers() -> Vec<RpcHandler> {
        let mut handlers = super::rpc_handlers![
            "getnep11balances" => Self::get_nep11_balances,
            "getnep11transfers" => Self::get_nep11_transfers,
            "getnep11properties" => Self::get_nep11_properties,
            "getnep11propertiesbycontracthashtokenid" => Self::get_nep11_properties_extended,
            "getnep17balances" => Self::get_nep17_balances,
            "getnep17transfers" => Self::get_nep17_transfers,
            "experimental_getbatchnep17balances" => crate::exchange_api::get_batch_nep17_balances,
        ];
        for handler in &mut handlers {
            let name = handler.descriptor().name.as_str();
            let raw: Option<std::sync::Arc<crate::rpc_server::RpcRawCallback>> = match name {
                "getnep17balances" => Some(std::sync::Arc::new(Self::get_nep17_balances_raw)),
                "getnep11balances" => Some(std::sync::Arc::new(Self::get_nep11_balances_raw)),
                _ => None,
            };
            if let Some(raw_cb) = raw {
                let current = std::mem::replace(
                    handler,
                    RpcHandler::new(handler.descriptor().clone(), handler.callback()),
                );
                *handler = current.with_raw_callback(raw_cb);
            }
        }
        handlers
    }

    fn get_nep11_balances_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        use std::io::Write;
        let (script_hash, assets) = asset_balances_raw::<Nep11BalanceKey>(server, params, NEP_11)?;
        let address_version = server.system().settings().address_version;
        let address = WalletHelper::to_address(&script_hash, address_version);

        let mut out = Vec::with_capacity(64 + assets.len() * 192);
        out.extend_from_slice(b"{\"address\":\"");
        out.extend_from_slice(address.as_bytes());
        out.extend_from_slice(b"\",\"balance\":[");
        for (idx, asset) in assets.into_iter().enumerate() {
            if idx > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&asset.head.json_head_prefix);
            out.extend_from_slice(b",\"tokens\":[");
            for (eidx, entry) in asset.entries.into_iter().enumerate() {
                if eidx > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(b"{\"amount\":\"");
                write_signed_le_decimal(&entry.amount_le, &mut out);
                let _ = write!(out, "\",\"lastupdatedblock\":{}", entry.last_updated_block);
                if let Some(token_id) = entry.token_id {
                    out.extend_from_slice(b",\"tokenid\":");
                    serde_json::to_writer(&mut out, &token_id).map_err(internal_error)?;
                }
                out.push(b'}');
            }
            out.extend_from_slice(b"]}");
        }
        out.extend_from_slice(b"]}");
        Ok(out)
    }

    fn get_nep11_balances(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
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

    fn get_nep11_transfers(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        get_transfers(server, params, NEP_11)
    }

    fn get_nep17_balances_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        use std::io::Write;
        let (script_hash, assets) = asset_balances_raw::<Nep17BalanceKey>(server, params, NEP_17)?;
        let address_version = server.system().settings().address_version;
        let address = WalletHelper::to_address(&script_hash, address_version);

        let mut out = Vec::with_capacity(64 + assets.len() * 160);
        out.extend_from_slice(b"{\"address\":\"");
        out.extend_from_slice(address.as_bytes());
        out.extend_from_slice(b"\",\"balance\":[");
        for (idx, asset) in assets.into_iter().enumerate() {
            if idx > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&asset.head.json_head_prefix);
            if let [entry] = asset.entries.as_slice() {
                out.extend_from_slice(b",\"amount\":\"");
                write_signed_le_decimal(&entry.amount_le, &mut out);
                let _ = write!(out, "\",\"lastupdatedblock\":{}", entry.last_updated_block);
            }
            out.push(b'}');
        }
        out.extend_from_slice(b"]}");
        Ok(out)
    }

    fn get_nep17_balances(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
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

    fn get_nep17_transfers(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        get_transfers(server, params, NEP_17)
    }

    fn get_nep11_properties(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Self::read_nep11_properties(server, params, false)
    }

    fn get_nep11_properties_extended(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Value, RpcError> {
        Self::read_nep11_properties(server, params, true)
    }

    fn read_nep11_properties(
        server: &RpcServer,
        params: &[Value],
        extended: bool,
    ) -> Result<Value, RpcError> {
        let service = tracker_service(server)?;
        if !service.settings().enabled_nep11() {
            let err = RpcError::method_not_found();
            return Err(if extended {
                err
            } else {
                err.with_data("getnep11properties")
            });
        }

        let system = server.system();
        let address_version = system.settings().address_version;
        let (script_hash, token_id) = if extended {
            (
                extended_property_address(params, address_version)?,
                parse_token_id_param(params, 1, "getnep11properties")?,
            )
        } else {
            parse_nep11_properties_params(params, address_version)?
        };

        let mut script = ScriptBuilder::new();
        emit_contract_call_with_arg(
            &mut script,
            &script_hash,
            "properties",
            CallFlags::READ_ONLY,
            &token_id,
        )?;

        // Pin a single read view during the call and release it before encoding the fields.
        let map = {
            let snapshot = system.try_read_snapshot().map_err(internal_error)?;
            let context = BalanceContext::new(snapshot.data_cache());
            let block = context
                .block(system.settings())
                .ok_or_else(RpcError::internal_server_error)?;
            let engine = TrackerBase::run_script_allow_fault(
                context.snapshot,
                Some(block),
                system.settings(),
                TEST_MODE_GAS,
                &script.into_array(),
                None,
            )?;
            if engine.state() != VMState::HALT {
                return Err(RpcError::execution_failed());
            }
            engine
                .result_stack()
                .peek(0)
                .map_err(internal_error)?
                .as_map()
                .map_err(internal_error)?
        };
        const MAX_NEP11_PROPERTIES_BYTES: usize = 2 * 1024 * 1024;
        let mut total_bytes = 0usize;
        let mut result = Map::new();
        for (key, value) in map.iter() {
            if matches!(
                value,
                StackItem::Array(_) | StackItem::Struct(_) | StackItem::Map(_)
            ) {
                continue;
            }
            let key_bytes =
                property_bytes(key).map_err(|_| internal_error("unexpected null key"))?;
            let key_text = String::from_utf8(key_bytes.into_owned()).map_err(internal_error)?;
            let field = if matches!(value, StackItem::Null) {
                total_bytes = total_bytes.saturating_add(key_text.len() + 4);
                Value::Null
            } else {
                let bytes = property_bytes(value).map_err(internal_error)?;
                let encoded = if NEP11_PROPERTIES.contains(&key_text.as_str()) {
                    String::from_utf8(bytes.into_owned()).map_err(internal_error)?
                } else {
                    Base64::encode(bytes.as_ref())
                };
                total_bytes = total_bytes.saturating_add(key_text.len() + encoded.len());
                Value::String(encoded)
            };
            if total_bytes > MAX_NEP11_PROPERTIES_BYTES {
                return Err(internal_error(
                    "NEP-11 properties response exceeds size limit",
                ));
            }
            result.insert(key_text, field);
        }
        Ok(Value::Object(result))
    }
}

fn property_bytes(item: &StackItem) -> neo_vm::VmResult<Cow<'_, [u8]>> {
    match item {
        StackItem::ByteString(bytes) => Ok(Cow::Borrowed(bytes.as_slice())),
        StackItem::Buffer(buffer) => Ok(Cow::Owned(buffer.data())),
        _ => item.as_bytes().map(Cow::Owned),
    }
}

/// `getnep11transfers` and `getnep17transfers`: the newest transfers of an
/// account within a timestamp window, per direction.
fn get_transfers(
    server: &RpcServer,
    params: &[Value],
    standard: TokenStandard,
) -> Result<Value, RpcError> {
    let service = tracker_service(server)?;
    if !(standard.enabled)(service.settings()) {
        return Err(RpcError::method_not_found().with_data(format!("{}transfers", standard.family)));
    }

    // C# registers each enabled tracker, then binds all arguments before
    // entering the handler that checks whether transfer history is enabled.
    let address_version = server.system().settings().address_version;
    let script_hash = parse_address_param(params, address_version)?;
    let mut start = transfer_time(params.get(1))?;
    let mut end = transfer_time(params.get(2))?;
    if !service.settings().track_history {
        return Err(RpcError::method_not_found());
    }
    if start == 0 || end == 0 {
        let now = unix_millis();
        if start == 0 {
            start = now.saturating_sub(DEFAULT_TRANSFER_WINDOW_MS);
        }
        if end == 0 {
            end = now;
        }
    }
    if end < start {
        return Err(RpcError::invalid_params());
    }

    let (_, sent_prefix, received_prefix) = (standard.prefixes)();
    let max_results = service.settings().max_results as usize;
    let (sent, received) = if max_results == 0 {
        (Value::Array(Vec::new()), Value::Array(Vec::new()))
    } else {
        // A tracker commit publishes both directions together.
        let snapshot = service.store().try_snapshot().map_err(internal_error)?;
        let read = |prefix| {
            (standard.transfers)(
                snapshot.as_ref(),
                prefix,
                &script_hash,
                start,
                end,
                address_version,
                max_results,
            )
        };
        (read(sent_prefix)?, read(received_prefix)?)
    };

    Ok(Value::Object(Map::from_iter([
        (
            "address".to_string(),
            Value::String(WalletHelper::to_address(&script_hash, address_version)),
        ),
        ("sent".to_string(), sent),
        ("received".to_string(), received),
    ])))
}
