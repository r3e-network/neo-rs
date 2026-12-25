use crate::rpc_error::RpcError;
use crate::rpc_helpers::{internal_error, invalid_params, invalid_read_value, required_read_param};
use crate::rpc_relay;
use crate::rpc_server::RpcServer;
use crate::smart_contract::helpers::contract_parameter_to_stack_value;
use neo_cryptography::{Base64, ECCurve, ECPoint, Hex};
use neo_execution::contract_parameter::ContractParameter;
use neo_primitives::codec::Serializable;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::transaction::{MAX_TRANSACTION_SIZE, Transaction};
use neo_protocol::witness::Witness;
use neo_vm::ScriptBuilder;
use serde_json::{Map, Value};
use std::collections::HashMap;

const TX_VERIFIABLE_TYPE: &str = "Neo.Network.P2P.Payloads.Transaction";
const NON_TX_VERIFIABLE_TYPES: &[&str] = &[
    "Neo.Network.P2P.Payloads.Block",
    "Neo.Network.P2P.Payloads.Header",
    "Neo.Network.P2P.Payloads.ExtensiblePayload",
];

struct ParsedContextItem {
    script: Option<Vec<u8>>,
    parameters: Vec<ContractParameter>,
    has_null_param: bool,
}

fn context_err(detail: impl std::fmt::Display) -> RpcError {
    invalid_params(format!("Invalid signature context: {detail}"))
}

fn is_valid_parameter_type(ty: &str) -> bool {
    matches!(
        ty,
        "Boolean"
            | "Integer"
            | "ByteArray"
            | "String"
            | "Hash160"
            | "Hash256"
            | "PublicKey"
            | "Signature"
            | "Array"
            | "Map"
            | "Void"
            | "Any"
            | "InteropInterface"
    )
}

fn parse_context_item(value: &Value) -> Result<ParsedContextItem, RpcError> {
    let obj = value
        .as_object()
        .ok_or_else(|| context_err("context item must be a JSON object"))?;

    let script = match obj.get("script") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(
            Base64::try_decode(s).map_err(|err| context_err(format!("invalid script: {err}")))?,
        ),
        Some(_) => return Err(context_err("invalid script type")),
    };

    let params_array = obj
        .get("parameters")
        .and_then(Value::as_array)
        .ok_or_else(|| context_err("missing or invalid 'parameters' array"))?;

    let mut parameters = Vec::with_capacity(params_array.len());
    let mut has_null_param = false;
    for entry in params_array {
        let entry_obj = entry
            .as_object()
            .ok_or_else(|| context_err("parameter entry must be a JSON object"))?;
        let type_str = entry_obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| context_err("parameter missing 'type' field"))?;
        if !is_valid_parameter_type(type_str) {
            return Err(context_err(format!(
                "unknown contract parameter type: {type_str}"
            )));
        }
        if entry_obj.get("value").is_none_or(Value::is_null) {
            has_null_param = true;
            continue;
        }
        let param = ContractParameter::from_json(entry).map_err(context_err)?;
        parameters.push(param);
    }

    if let Some(signatures_val) = obj.get("signatures")
        && !signatures_val.is_null()
    {
        let signatures_obj = signatures_val
            .as_object()
            .ok_or_else(|| context_err("'signatures' must be a JSON object"))?;
        for (pubkey_hex, sig_val) in signatures_obj {
            let pubkey_bytes = Hex::try_decode(pubkey_hex)
                .map_err(|_| context_err(format!("invalid public key '{pubkey_hex}'")))?;
            ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &pubkey_bytes)
                .map_err(|err| context_err(format!("invalid public key '{pubkey_hex}': {err}")))?;
            let sig_str = sig_val
                .as_str()
                .ok_or_else(|| context_err("signature value must be a Base64 string"))?;
            Base64::try_decode(sig_str)
                .map_err(|err| context_err(format!("invalid signature base64: {err}")))?;
        }
    }

    Ok(ParsedContextItem {
        script,
        parameters,
        has_null_param,
    })
}

fn parse_context_object(
    obj: &Map<String, Value>,
    expected_network: u32,
) -> Result<Transaction, RpcError> {
    let type_name = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| context_err("missing 'type' field"))?;

    if NON_TX_VERIFIABLE_TYPES.contains(&type_name) {
        return Err(invalid_params("Only support to relay transaction."));
    }
    if type_name != TX_VERIFIABLE_TYPE {
        return Err(context_err(format!("unknown type '{type_name}'")));
    }

    let data_b64 = obj
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| context_err("missing 'data' field"))?;
    let data = Base64::try_decode(data_b64)
        .map_err(|err| context_err(format!("invalid base64 data: {err}")))?;
    let mut tx = Transaction::from_unsigned_bytes(&data).map_err(context_err)?;

    if let Some(hash_val) = obj.get("hash")
        && !hash_val.is_null()
    {
        let hash_str = hash_val
            .as_str()
            .ok_or_else(|| context_err("'hash' must be a string"))?;
        let parsed_hash = UInt256::parse(hash_str)
            .map_err(|err| context_err(format!("invalid hash '{hash_str}': {err}")))?;
        if parsed_hash != tx.hash() {
            return Err(context_err(format!(
                "json['hash']({parsed_hash}) != {}",
                tx.hash()
            )));
        }
    }

    let network = obj
        .get("network")
        .and_then(Value::as_f64)
        .ok_or_else(|| context_err("missing or invalid 'network' field"))?;
    if !network.is_finite()
        || network.fract() != 0.0
        || network < 0.0
        || network > f64::from(u32::MAX)
    {
        return Err(context_err(format!(
            "json['network']({network}) is not a valid network magic"
        )));
    }
    if (network as u32) != expected_network {
        return Err(context_err(format!(
            "json['network']({}) != {expected_network}",
            network as u32
        )));
    }

    let items_obj = obj
        .get("items")
        .and_then(Value::as_object)
        .ok_or_else(|| context_err("missing or invalid 'items' object"))?;
    let mut items = HashMap::with_capacity(items_obj.len());
    for (hash_str, item_val) in items_obj {
        let script_hash = UInt160::parse(hash_str)
            .map_err(|err| context_err(format!("invalid item script hash '{hash_str}': {err}")))?;
        let parsed_item = parse_context_item(item_val)?;
        items.insert(script_hash, parsed_item);
    }

    let signers = tx.signers();
    let completed = items.len() >= signers.len()
        && items.values().all(|item| !item.has_null_param)
        && signers
            .iter()
            .all(|signer| items.contains_key(&signer.account));
    if !completed {
        return Err(invalid_params("The signature is incomplete."));
    }

    let mut witnesses = Vec::with_capacity(signers.len());
    for signer in signers {
        let item = &items[&signer.account];
        let mut sb = ScriptBuilder::new();
        for param in item.parameters.iter().rev() {
            let stack_val = contract_parameter_to_stack_value(param)?;
            sb.emit_push_stack_value(&stack_val)
                .map_err(|err| invalid_params(err.to_string()))?;
        }
        witnesses.push(Witness::new_with_scripts(
            sb.to_array(),
            item.script.clone().unwrap_or_default(),
        ));
    }
    tx.set_witnesses(witnesses);
    Ok(tx)
}

pub(super) fn relay(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
    let token = required_read_param(params, 0, "contextJson")?;
    let Some(obj) = token.as_object() else {
        return Err(invalid_read_value("Invalid JSON object", token));
    };

    let transaction = parse_context_object(obj, server.system().settings().network)?;
    if transaction.size() > MAX_TRANSACTION_SIZE {
        return Err(
            RpcError::invalid_size().with_data("Transaction size exceeds the maximum allowed.")
        );
    }

    let relay_result = rpc_relay::with_relay_responder(server, move |reply| {
        server
            .system()
            .tx_router_actor()
            .try_enqueue_preverify_from(transaction, true, Some(reply))
            .map_err(|err| internal_error(err.clone()))
    })?;
    rpc_relay::map_relay_result(relay_result)
}
