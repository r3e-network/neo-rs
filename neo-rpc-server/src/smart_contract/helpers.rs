use neo_cryptography::Base64;
use neo_json::JToken;
use neo_primitives::CallFlags;
use neo_primitives::UInt160;
use neo_protocol::payloads::Signer;
use neo_protocol::witness::Witness;
use neo_rpc_client::serialization::stack_item_json::stack_item_rpc_json_deferred_size_check;
use neo_smart_contract::application_engine::ApplicationEngine;
use neo_smart_contract::contract_parameter::{ContractParameter, ContractParameterValue};
use neo_vm::{NotifyEventArgs, ScriptBuilder, StackItem, StackValue, VmState};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::diagnostic::{Diagnostic, DiagnosticInvocation};
use crate::model::signers_and_witnesses::SignersAndWitnesses;
use crate::parameter_converter::{ConversionContext, ParameterConverter};
use crate::rpc_exception::RpcException;
pub(super) use crate::rpc_helpers::{
    expect_string_param, expect_u32_param, internal_error, invalid_params,
};
use crate::rpc_server::RpcServer;
use crate::session::Session;

const INVALID_OPERATION_CODE: i32 = -2146233079;

pub(super) fn parse_contract_parameters(
    arg: Option<&Value>,
) -> Result<Vec<ContractParameter>, RpcException> {
    match arg {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| ContractParameter::from_json(value).map_err(invalid_params))
            .collect(),
        Some(_) => Err(invalid_params("args must be an array")),
    }
}

pub(super) fn final_rpc_vm_state_string(state: VmState) -> Result<String, RpcException> {
    // Final RPC results must project through the shared neo-vm state
    // semantics — local BREAK/NONE debug states are never exposed.
    state
        .final_name()
        .map(str::to_string)
        .ok_or_else(|| internal_error(format!("non-final VM state for RPC result: {state:?}")))
}

pub(super) fn parse_signers_and_witnesses(
    server: &RpcServer,
    value: Option<&Value>,
) -> Result<(Option<Vec<Signer>>, Option<Vec<Witness>>), RpcException> {
    let Some(token_value) = value else {
        return Ok((None, None));
    };
    let jtoken: JToken = serde_json::from_value(token_value.clone())
        .map_err(|err| invalid_params(err.to_string()))?;
    let ctx = ConversionContext::new(server.system().settings().address_version);
    let parsed = ParameterConverter::convert::<SignersAndWitnesses>(&jtoken, &ctx)?;
    let signers = if parsed.signers().is_empty() {
        None
    } else {
        Some(parsed.signers().to_vec())
    };
    let witnesses = if parsed.witnesses().is_empty() {
        None
    } else {
        Some(parsed.witnesses().to_vec())
    };
    Ok((signers, witnesses))
}

pub(super) fn build_dynamic_call_script(
    script_hash: UInt160,
    operation: &str,
    parameters: &[ContractParameter],
) -> Result<Vec<u8>, RpcException> {
    let args = parameters
        .iter()
        .map(contract_parameter_to_stack_value)
        .collect::<Result<Vec<_>, _>>()?;
    let mut builder = ScriptBuilder::new();

    if args.is_empty() {
        builder.emit_opcode(neo_vm::OpCode::NEWARRAY0);
    } else {
        for item in args.iter().rev() {
            builder
                .emit_push_stack_value(item)
                .map_err(|err| internal_error(err.to_string()))?;
        }
        builder.emit_push_int(args.len() as i64);
        builder.emit_opcode(neo_vm::OpCode::PACK);
    }

    crate::rpc_helpers::emit_contract_invocation(
        &mut builder,
        &script_hash,
        operation,
        CallFlags::ALL,
    )
    .map_err(internal_error)?;

    Ok(builder.to_array())
}

pub(super) fn contract_parameter_to_stack_value(
    parameter: &ContractParameter,
) -> Result<StackValue, RpcException> {
    match &parameter.value {
        ContractParameterValue::Any | ContractParameterValue::Void => Ok(StackValue::Null),
        ContractParameterValue::Boolean(value) => Ok(StackValue::Boolean(*value)),
        // Kept at full width: `emit_push_bigint` picks PUSHINT8..256 and rejects
        // anything wider than 32 bytes, exactly like C# `EmitPush(BigInteger)`.
        ContractParameterValue::Integer(value) => {
            Ok(StackValue::BigInteger(value.to_signed_bytes_le()))
        }
        ContractParameterValue::Hash160(value) => Ok(StackValue::ByteString(value.to_bytes())),
        ContractParameterValue::Hash256(value) => {
            Ok(StackValue::ByteString(value.to_array().to_vec()))
        }
        ContractParameterValue::ByteArray(bytes) | ContractParameterValue::Signature(bytes) => {
            Ok(StackValue::ByteString(bytes.clone()))
        }
        ContractParameterValue::PublicKey(point) => Ok(StackValue::ByteString(point.clone())),
        ContractParameterValue::String(value) => {
            Ok(StackValue::ByteString(value.as_bytes().to_vec()))
        }
        ContractParameterValue::Array(items) => {
            let converted = items
                .iter()
                .map(contract_parameter_to_stack_value)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(StackValue::Array(converted))
        }
        ContractParameterValue::Map(entries) => {
            let mut map = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                map.push((
                    contract_parameter_to_stack_value(key)?,
                    contract_parameter_to_stack_value(value)?,
                ));
            }
            Ok(StackValue::Map(map))
        }
        ContractParameterValue::InteropInterface => Err(invalid_params(
            "InteropInterface parameters are not supported in invoke RPCs",
        )),
    }
}

/// Default byte budget for one RPC response's materialised stack values.
///
/// Without a shared budget a single invoke can force the node to build an
/// arbitrarily large JSON tree (result stack plus every notification state
/// entry) regardless of the per-item `MaxStackSize` check.
pub(super) const DEFAULT_RESPONSE_BUDGET_BYTES: usize = 2 * 1024 * 1024;

/// Converts a stack item to JSON, charging the conversion against the
/// response-wide `remaining_budget`.
///
/// The budget is decremented by the serialized size of the produced value and
/// the call fails once it is exhausted, so callers must stop materialising
/// further values for the same response.
pub(super) fn stack_item_to_json(
    item: &StackItem,
    session: Option<&mut Session>,
    remaining_budget: &mut usize,
) -> Result<Value, RpcException> {
    stack_item_to_json_with_budget(item, session, None, remaining_budget)
}

/// Converts a single stack item with a per-item size ceiling.
///
/// Used by paths that expose exactly one value per call (contract
/// verification), where the per-item check already bounds the output and a
/// response-wide budget would only reject legitimate multi-item stacks.
pub(super) fn stack_item_to_json_limited(
    item: &StackItem,
    session: Option<&mut Session>,
    max_size: usize,
) -> Result<Value, RpcException> {
    let mut budget = usize::MAX;
    stack_item_to_json_with_budget(item, session, Some(max_size), &mut budget)
}

fn stack_item_to_json_with_budget(
    item: &StackItem,
    session: Option<&mut Session>,
    max_size: Option<usize>,
    remaining_budget: &mut usize,
) -> Result<Value, RpcException> {
    let mut value = stack_item_rpc_json_deferred_size_check(item, max_size)
        .map_err(|err| stack_item_error(err.to_string()))?;
    if let StackItem::InteropInterface(iface) = item
        && let Some(session) = session
        && let Some(iterator_id) = session.register_iterator_interface(iface)
        && let Value::Object(obj) = &mut value
    {
        obj.insert(
            "interface".to_string(),
            Value::String("IIterator".to_string()),
        );
        obj.insert("id".to_string(), Value::String(iterator_id.to_string()));
    }
    charge_response_budget(&value, remaining_budget)?;
    Ok(value)
}

/// Approximates the serialized size of a JSON value without allocating.
fn json_value_size(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(number) => number.to_string().len(),
        Value::String(text) => text.len().saturating_add(2),
        Value::Array(items) => items
            .iter()
            .fold(items.len().saturating_add(2), |total, item| {
                total
                    .saturating_add(json_value_size(item))
                    .saturating_add(1)
            }),
        Value::Object(entries) => {
            entries
                .values()
                .fold(entries.len().saturating_add(2), |total, entry| {
                    total
                        .saturating_add(json_value_size(entry))
                        .saturating_add(4)
                })
        }
    }
}

fn charge_response_budget(value: &Value, remaining_budget: &mut usize) -> Result<(), RpcException> {
    let size = json_value_size(value);
    if size > *remaining_budget {
        *remaining_budget = 0;
        return Err(stack_item_error(
            "response size budget exhausted while materialising invoke result",
        ));
    }
    *remaining_budget -= size;
    Ok(())
}

fn stack_item_error(message: impl Into<String>) -> RpcException {
    RpcException::new(INVALID_OPERATION_CODE, message.into())
}

/// Serializes a notification the way every node does: `state` is the JSON of
/// one `Array` stack item (`{"type":"Array","value":[...]}`), not a bare
/// array, so the node's own client model and other nodes' clients read it.
pub(super) fn notification_to_json(
    notification: &NotifyEventArgs,
    mut session: Option<&mut Session>,
    remaining_budget: &mut usize,
) -> Result<Value, RpcException> {
    let mut state = Vec::new();
    for entry in &notification.state {
        state.push(stack_item_to_json(
            entry,
            session.as_deref_mut(),
            remaining_budget,
        )?);
    }
    let state = json!({ "type": "Array", "value": state });
    charge_response_budget(&state, remaining_budget)?;
    Ok(json!({
        "eventname": notification.event_name,
        "contract": notification.script_hash.to_string(),
        "state": state,
    }))
}

pub(super) fn diagnostic_invocation_to_json(diagnostic: &Diagnostic) -> Value {
    fn to_json_node(node: DiagnosticInvocation) -> Value {
        let mut obj = Map::new();
        obj.insert("hash".to_string(), Value::String(node.hash.to_string()));
        if !node.children.is_empty() {
            let children = node
                .children
                .into_iter()
                .map(to_json_node)
                .collect::<Vec<_>>();
            obj.insert("call".to_string(), Value::Array(children));
        }
        Value::Object(obj)
    }

    match diagnostic.invocation_root() {
        Some(root) => to_json_node(root),
        None => Value::Null,
    }
}

pub(super) fn diagnostic_storage_changes(engine: &ApplicationEngine) -> Value {
    let changes = engine.snapshot_cache().tracked_items();
    let entries = changes
        .into_iter()
        .map(|(key, trackable)| {
            json!({
                "state": format!("{:?}", trackable.state),
                "key": Base64::encode(key.to_array()),
                "value": Base64::encode(&*trackable.item.value_bytes()),
            })
        })
        .collect::<Vec<_>>();
    Value::Array(entries)
}

pub(super) fn expect_uuid_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<Uuid, RpcException> {
    let text = expect_string_param(params, index, method)?;
    Uuid::parse_str(text.trim())
        .map_err(|_| invalid_params(format!("{method} expects GUID parameter {}", index + 1)))
}
