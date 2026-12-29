use crate::rpc_error::RpcError;
use crate::rpc_helpers::{invalid_params, invalid_read_value, required_read_param};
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
                "unknown contract parameter type: {}",
                crate::rpc_helpers::preview_text(type_str)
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
        let mut seen_keys = std::collections::HashSet::with_capacity(signatures_obj.len());
        for (pubkey_hex, sig_val) in signatures_obj {
            let shown_key = crate::rpc_helpers::preview_text(pubkey_hex);
            let pubkey_bytes = Hex::try_decode(pubkey_hex)
                .map_err(|_| context_err(format!("invalid public key '{shown_key}'")))?;
            let point = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &pubkey_bytes)
                .map_err(|err| context_err(format!("invalid public key '{shown_key}': {err}")))?;
            let canonical = point
                .encode_point(true)
                .map_err(|err| context_err(format!("invalid public key '{shown_key}': {err}")))?;
            if !seen_keys.insert(canonical) {
                return Err(context_err(format!(
                    "duplicate signature public key '{shown_key}'"
                )));
            }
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
        return Err(context_err(format!(
            "unknown type '{}'",
            crate::rpc_helpers::preview_text(type_name)
        )));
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
        let parsed_hash = UInt256::parse(hash_str).map_err(|err| {
            context_err(format!(
                "invalid hash '{}': {err}",
                crate::rpc_helpers::preview_text(hash_str)
            ))
        })?;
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
        let shown_hash = crate::rpc_helpers::preview_text(hash_str);
        let script_hash = UInt160::parse(hash_str).map_err(|err| {
            context_err(format!("invalid item script hash '{shown_hash}': {err}"))
        })?;
        let parsed_item = parse_context_item(item_val)?;
        if items.insert(script_hash, parsed_item).is_some() {
            return Err(context_err(format!(
                "duplicate item script hash '{shown_hash}'"
            )));
        }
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
        let invocation = sb.to_array();
        if invocation.len() > neo_protocol::witness::MAX_INVOCATION_SCRIPT {
            return Err(invalid_params("Invocation script exceeds 1024 bytes"));
        }
        let verification = item.script.clone().unwrap_or_default();
        if verification.len() > neo_protocol::witness::MAX_VERIFICATION_SCRIPT {
            return Err(invalid_params("Verification script exceeds 1024 bytes"));
        }
        witnesses.push(Witness::new_with_scripts(invocation, verification));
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
    let size_bytes = transaction.size();
    if size_bytes > MAX_TRANSACTION_SIZE {
        return Err(
            RpcError::invalid_size().with_data("Transaction size exceeds the maximum allowed.")
        );
    }
    let wire = transaction
        .try_to_bytes()
        .map_err(|err| invalid_params(format!("Invalid transaction: {err}")))?;
    Transaction::from_bytes(&wire)
        .map_err(|err| invalid_params(format!("Invalid transaction: {err}")))?;
    super::admit_raw_transaction(server, transaction, size_bytes, "relay")
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_primitives::WitnessScope;
    use neo_protocol::signer::Signer;
    use serde_json::json;

    #[test]
    fn relay_rejects_duplicate_keys_and_points() {
        let kp = neo_wallets::KeyPair::generate().unwrap();
        let compressed = Hex::encode(kp.compressed_public_key());
        let uncompressed = Hex::encode(
            kp.get_public_key_point()
                .unwrap()
                .encode_point(false)
                .unwrap(),
        );
        let sig_b64 = Base64::encode([0x33u8; 64]);

        let mut sigs = Map::new();
        sigs.insert(compressed, Value::String(sig_b64.clone()));
        sigs.insert(uncompressed, Value::String(sig_b64));
        let err = parse_context_item(&json!({
            "script": Base64::encode([]),
            "parameters": [],
            "signatures": sigs,
        }))
        .err()
        .expect("expected duplicate key error");
        assert!(
            err.to_string().contains("duplicate signature public key"),
            "{err:?}"
        );

        let hash = UInt160::from([0x44; 20]);
        let mut tx = Transaction::new();
        tx.set_script(vec![neo_vm::OpCode::RET as u8]);
        tx.set_signers(vec![Signer::new(hash, WitnessScope::NONE)]);
        let mut writer = neo_primitives::codec::BinaryWriter::new();
        tx.serialize_unsigned(&mut writer).unwrap();
        let data_b64 = Base64::encode(writer.into_bytes());
        let with_prefix = hash.to_string();
        let bare = with_prefix.trim_start_matches("0x").to_string();
        let mut items = Map::new();
        items.insert(with_prefix, json!({ "parameters": [] }));
        items.insert(bare, json!({ "parameters": [] }));
        let ctx = json!({
            "type": TX_VERIFIABLE_TYPE,
            "data": data_b64,
            "network": 860_833_102u32,
            "items": items,
        });
        let err2 = parse_context_object(ctx.as_object().unwrap(), 860_833_102).unwrap_err();
        assert!(
            err2.to_string().contains("duplicate item script hash"),
            "{err2:?}"
        );
    }

    #[test]
    fn relay_rejects_oversized_witness_scripts() {
        let script = vec![neo_vm::OpCode::NOP as u8; 1025];
        let hash = UInt160::from_script(&script);
        let mut tx = Transaction::new();
        tx.set_script(vec![neo_vm::OpCode::RET as u8]);
        tx.set_signers(vec![Signer::new(hash, WitnessScope::NONE)]);
        let mut writer = neo_primitives::codec::BinaryWriter::new();
        tx.serialize_unsigned(&mut writer).unwrap();
        let data_b64 = Base64::encode(writer.into_bytes());

        let mut items = Map::new();
        items.insert(
            hash.to_string(),
            json!({ "script": Base64::encode(&script), "parameters": [], "signatures": {} }),
        );
        let ctx = json!({
            "type": TX_VERIFIABLE_TYPE,
            "data": data_b64,
            "network": 860_833_102u32,
            "items": items,
        });
        let err = parse_context_object(ctx.as_object().unwrap(), 860_833_102).unwrap_err();
        assert_eq!(err.code(), -32602);
    }
}
