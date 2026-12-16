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

use crate::diagnostic::DiagnosticInvocation;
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
    if token_value.is_null() {
        return Ok((None, None));
    }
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

pub(crate) fn contract_parameter_to_stack_value(
    parameter: &ContractParameter,
) -> Result<StackValue, RpcException> {
    match &parameter.value {
        ContractParameterValue::Any
        | ContractParameterValue::Void
        | ContractParameterValue::Null(_)
        | ContractParameterValue::InteropInterface => Ok(StackValue::Null),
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
    }
}

/// Default byte budget for one RPC response's materialised stack values.
///
/// Without a shared budget a single invoke can force the node to build an
/// arbitrarily large JSON tree (result stack plus every notification state
/// entry) regardless of the per-item `MaxStackSize` check.
pub(super) const DEFAULT_RESPONSE_BUDGET_BYTES: usize = 2 * 1024 * 1024;

pub(super) enum IteratorRenderMode<'a> {
    Session(&'a mut Session),
    Inline {
        session: &'a mut Session,
        max_items: usize,
    },
}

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
    let mut mode = session.map(IteratorRenderMode::Session);
    stack_item_to_json_with_mode(item, &mut mode, None, remaining_budget, 0)
}

/// Converts a stack item to JSON using an explicit iterator rendering mode.
pub(super) fn stack_item_to_json_with_mode(
    item: &StackItem,
    mode: &mut Option<IteratorRenderMode<'_>>,
    max_size: Option<usize>,
    remaining_budget: &mut usize,
    inline_depth: usize,
) -> Result<Value, RpcException> {
    if *remaining_budget == 0 {
        return Err(stack_item_error(
            "response size budget exhausted while materialising invoke result",
        ));
    }
    let effective_limit = Some(max_size.map_or(*remaining_budget, |m| m.min(*remaining_budget)));
    let mut value = match stack_item_rpc_json_deferred_size_check(item, effective_limit) {
        Ok(value) => value,
        Err(err) => {
            let message = err.to_string();
            if message.contains("Max size reached")
                && max_size.is_none_or(|m| *remaining_budget <= m)
            {
                *remaining_budget = 0;
            }
            return Err(stack_item_error(message));
        }
    };
    charge_response_budget(&value, remaining_budget)?;
    if mode.is_some() {
        enrich_interop_interfaces(
            item,
            &mut value,
            mode,
            max_size,
            remaining_budget,
            inline_depth,
        )?;
    }
    Ok(value)
}

/// Converts a single stack item with both a per-item size ceiling and a
/// shared response-wide `remaining_budget`.
///
/// Used by contract verification paths so repeated stack items cannot blow past
/// `DEFAULT_RESPONSE_BUDGET_BYTES` in aggregate even when each individual item
/// stays under `max_size`.
pub(super) fn stack_item_to_json_limited(
    item: &StackItem,
    session: Option<&mut Session>,
    max_size: usize,
    remaining_budget: &mut usize,
) -> Result<Value, RpcException> {
    let mut mode = session.map(IteratorRenderMode::Session);
    stack_item_to_json_with_mode(item, &mut mode, Some(max_size), remaining_budget, 0)
}

fn enrich_interop_interfaces(
    root_item: &StackItem,
    root_value: &mut Value,
    mode: &mut Option<IteratorRenderMode<'_>>,
    max_size: Option<usize>,
    remaining_budget: &mut usize,
    inline_depth: usize,
) -> Result<(), RpcException> {
    let mut work: Vec<(StackItem, &mut Value)> = vec![(root_item.clone(), root_value)];
    while let Some((cur_item, cur_val)) = work.pop() {
        match (cur_item, cur_val) {
            (StackItem::InteropInterface(iface), Value::Object(obj)) => {
                match mode.as_mut() {
                    Some(IteratorRenderMode::Session(session)) => {
                        if let Some(iterator_id) = session.register_iterator_interface(&iface) {
                            let id_str = iterator_id.to_string();
                            // Account for `"interface":"IIterator"` and `"id":"<uuid>"` JSON overhead.
                            let overhead = 25usize.saturating_add(id_str.len());
                            charge_budget_bytes(overhead, remaining_budget)?;
                            obj.insert(
                                "interface".to_string(),
                                Value::String("IIterator".to_string()),
                            );
                            obj.insert("id".to_string(), Value::String(id_str));
                        }
                    }
                    Some(IteratorRenderMode::Inline { session, max_items }) => {
                        let max_items = *max_items;
                        if let Some((items, truncated)) =
                            session.drain_iterator_interface(&iface, max_items)
                        {
                            // Account for `"interface":"IIterator","iterator":[...],"truncated":bool`.
                            let overhead = 55usize.saturating_add(items.len().saturating_mul(2));
                            charge_budget_bytes(overhead, remaining_budget)?;
                            let mut rendered = Vec::with_capacity(items.len());
                            for entry in items {
                                let mut nested_mode = if inline_depth < 4 {
                                    Some(IteratorRenderMode::Inline { session, max_items })
                                } else {
                                    None
                                };
                                rendered.push(stack_item_to_json_with_mode(
                                    &entry,
                                    &mut nested_mode,
                                    max_size,
                                    remaining_budget,
                                    inline_depth + 1,
                                )?);
                            }
                            obj.insert(
                                "interface".to_string(),
                                Value::String("IIterator".to_string()),
                            );
                            obj.insert("iterator".to_string(), Value::Array(rendered));
                            obj.insert("truncated".to_string(), Value::Bool(truncated));
                        }
                    }
                    None => {}
                }
            }
            (StackItem::Array(arr), Value::Object(obj)) => {
                if let Some(Value::Array(vals)) = obj.get_mut("value") {
                    for (child_item, child_val) in
                        arr.items().into_iter().zip(vals.iter_mut()).rev()
                    {
                        work.push((child_item, child_val));
                    }
                }
            }
            (StackItem::Struct(structure), Value::Object(obj)) => {
                if let Some(Value::Array(vals)) = obj.get_mut("value") {
                    for (child_item, child_val) in
                        structure.items().into_iter().zip(vals.iter_mut()).rev()
                    {
                        work.push((child_item, child_val));
                    }
                }
            }
            (StackItem::Map(map), Value::Object(obj)) => {
                if let Some(Value::Array(entries)) = obj.get_mut("value") {
                    for ((_k, entry_item), entry_val) in map.iter().zip(entries.iter_mut()).rev() {
                        if let Some(entry_val_mut) = entry_val
                            .as_object_mut()
                            .and_then(|map_obj| map_obj.get_mut("value"))
                        {
                            work.push((entry_item, entry_val_mut));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Approximates the serialized size of a JSON value iteratively without allocating.
pub(super) fn json_value_size(value: &Value) -> usize {
    let mut total = 0usize;
    let mut pending = vec![value];
    while let Some(current) = pending.pop() {
        let added = match current {
            Value::Null => 4,
            Value::Bool(_) => 5,
            Value::Number(number) => number.to_string().len(),
            Value::String(text) => text.len().saturating_add(2),
            Value::Array(items) => {
                pending.extend(items.iter());
                items.len().saturating_mul(2).saturating_add(2)
            }
            Value::Object(entries) => {
                let mut overhead = entries.len().saturating_add(2);
                for (key, entry) in entries {
                    overhead = overhead.saturating_add(key.len()).saturating_add(4);
                    pending.push(entry);
                }
                overhead
            }
        };
        total = total.saturating_add(added);
    }
    total
}

fn charge_budget_bytes(size: usize, remaining_budget: &mut usize) -> Result<(), RpcException> {
    if size > *remaining_budget {
        *remaining_budget = 0;
        return Err(stack_item_error(
            "response size budget exhausted while materialising invoke result",
        ));
    }
    *remaining_budget -= size;
    Ok(())
}

pub(super) fn charge_response_budget(
    value: &Value,
    remaining_budget: &mut usize,
) -> Result<(), RpcException> {
    charge_budget_bytes(json_value_size(value), remaining_budget)
}

fn stack_item_error(message: impl Into<String>) -> RpcException {
    RpcException::new(INVALID_OPERATION_CODE, message.into())
}

/// Serializes a notification the way every node does: `state` is the JSON of
/// one `Array` stack item (`{"type":"Array","value":[...]}`), not a bare
/// array, so the node's own client model and other nodes' clients read it.
#[cfg(test)]
pub(super) fn notification_to_json(
    notification: &NotifyEventArgs,
    session: Option<&mut Session>,
    remaining_budget: &mut usize,
) -> Result<Value, RpcException> {
    let mut mode = session.map(IteratorRenderMode::Session);
    notification_to_json_with_mode(notification, &mut mode, remaining_budget)
}

pub(super) fn notification_to_json_with_mode(
    notification: &NotifyEventArgs,
    mode: &mut Option<IteratorRenderMode<'_>>,
    remaining_budget: &mut usize,
) -> Result<Value, RpcException> {
    let mut state = Vec::new();
    for entry in &notification.state {
        state.push(stack_item_to_json_with_mode(
            entry,
            mode,
            None,
            remaining_budget,
            0,
        )?);
    }
    let contract = notification.script_hash.to_string();
    let wrapper_overhead = json_value_size(&json!({
        "eventname": notification.event_name,
        "contract": contract,
        "state": { "type": "Array", "value": Value::Array(Vec::new()) },
    }))
    .saturating_add(state.len().saturating_mul(2));
    charge_budget_bytes(wrapper_overhead, remaining_budget)?;
    let state = json!({ "type": "Array", "value": state });
    Ok(json!({
        "eventname": notification.event_name,
        "contract": contract,
        "state": state,
    }))
}

pub(super) struct DiagnosticStorageEntry {
    pub(super) state: String,
    pub(super) key: String,
    pub(super) value: String,
}

pub(super) fn snapshot_diagnostic_storage_changes_budgeted(
    engine: &ApplicationEngine,
    remaining_budget: &mut usize,
) -> Result<Vec<DiagnosticStorageEntry>, RpcException> {
    let tracked = engine.snapshot_cache().tracked_items();
    let mut entries = Vec::with_capacity(tracked.len().min(1024));
    for (key, trackable) in tracked {
        let state = format!("{:?}", trackable.state);
        let key_encoded = Base64::encode(key.to_array());
        let val_encoded = Base64::encode(&*trackable.item.value_bytes());
        let cost = state
            .len()
            .saturating_add(key_encoded.len())
            .saturating_add(val_encoded.len())
            .saturating_add(40);
        charge_budget_bytes(cost, remaining_budget)?;
        entries.push(DiagnosticStorageEntry {
            state,
            key: key_encoded,
            value: val_encoded,
        });
    }
    Ok(entries)
}

pub(super) fn diagnostic_storage_changes_to_json(entries: Vec<DiagnosticStorageEntry>) -> Value {
    Value::Array(
        entries
            .into_iter()
            .map(|entry| {
                json!({
                    "state": entry.state,
                    "key": entry.key,
                    "value": entry.value,
                })
            })
            .collect(),
    )
}

pub(crate) fn diagnostic_invocation_opt_to_json(root: Option<DiagnosticInvocation>) -> Value {
    let Some(root) = root else {
        return Value::Null;
    };

    enum WorkItem {
        Enter(DiagnosticInvocation),
        Finish {
            hash: UInt160,
            has_calls: bool,
            truncated: bool,
            child_count: usize,
        },
    }

    let mut stack = vec![WorkItem::Enter(root)];
    let mut results: Vec<Value> = Vec::new();

    while let Some(work) = stack.pop() {
        match work {
            WorkItem::Enter(node) => {
                let child_count = node.children.len();
                stack.push(WorkItem::Finish {
                    hash: node.hash,
                    has_calls: node.has_calls,
                    truncated: node.truncated,
                    child_count,
                });
                for child in node.children.into_iter().rev() {
                    stack.push(WorkItem::Enter(child));
                }
            }
            WorkItem::Finish {
                hash,
                has_calls,
                truncated,
                child_count,
            } => {
                let mut obj = Map::new();
                obj.insert("hash".to_string(), Value::String(hash.to_string()));
                if truncated {
                    obj.insert("truncated".to_string(), Value::Bool(true));
                }
                if has_calls || child_count > 0 {
                    let split_at = results.len().saturating_sub(child_count);
                    let children = results.split_off(split_at);
                    obj.insert("call".to_string(), Value::Array(children));
                }
                results.push(Value::Object(obj));
            }
        }
    }

    results.pop().unwrap_or(Value::Null)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_to_json_charges_state_once_plus_wrapper_overhead() {
        let payload = vec![0x42u8; 64];
        let notification = NotifyEventArgs {
            script_container: None,
            script_hash: UInt160::zero(),
            event_name: "Transfer".to_string(),
            state: vec![StackItem::from_byte_string(payload)],
        };

        let mut unlimited = usize::MAX;
        let rendered =
            notification_to_json(&notification, None, &mut unlimited).expect("render unlimited");
        let charged = usize::MAX - unlimited;

        let mut exact_budget = charged;
        notification_to_json(&notification, None, &mut exact_budget)
            .expect("exact single-pass notification budget must succeed");
        assert_eq!(exact_budget, 0);

        let total_size = json_value_size(&rendered);
        assert!(
            charged <= total_size + 8,
            "notification budget {charged} must stay near single-pass size {total_size}"
        );
    }

    #[test]
    fn typed_null_and_interop_interface_map_to_stack_null() {
        for json in [
            serde_json::json!({"type": "Hash160"}),
            serde_json::json!({"type": "Hash160", "value": null}),
            serde_json::json!({"type": "InteropInterface"}),
            serde_json::json!({"type": "Void"}),
            serde_json::json!({"type": "Any"}),
        ] {
            let param = ContractParameter::from_json(&json).expect("valid nullable param");
            let stack =
                contract_parameter_to_stack_value(&param).expect("maps to StackValue::Null");
            assert_eq!(stack, StackValue::Null);
        }
    }
}
