use crate::serialization::stack_item_json::{
    render_invoke_stack_item, stack_item_rpc_json_deferred_size_check,
};
use neo_cryptography::Base64;
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::contract_parameter::{ContractParameter, ContractParameterValue};
use neo_execution::iterators::IteratorInterop;
use neo_primitives::CallFlags;
use neo_primitives::UInt160;
use neo_protocol::payloads::Signer;
use neo_protocol::witness::Witness;
use neo_vm::{NotifyEventArgs, ScriptBuilder, StackItem, StackValue, VmState};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::diagnostic::{DiagnosticInvocation, MAX_DIAGNOSTIC_JSON_FRAMES};
use crate::model::signers_and_witnesses::SignersAndWitnesses;
use crate::parameter_converter::{ConversionContext, ParameterConverter};
use crate::rpc_error::RpcError;
pub(super) use crate::rpc_helpers::{
    expect_string_param, internal_error, invalid_params, invalid_read_value,
};
use crate::rpc_server::RpcServer;
use crate::session::Session;

pub(super) fn parse_contract_parameters(
    arg: Option<&Value>,
) -> Result<Vec<ContractParameter>, RpcError> {
    match arg {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                if !value.is_object() {
                    return Err(invalid_params(format!(
                        "Invalid ContractParameter at [{index}]"
                    )));
                }
                ContractParameter::from_json(value).map_err(invalid_params)
            })
            .collect(),
        Some(other) => Err(invalid_read_value("Invalid Addresses", other)),
    }
}

pub(super) fn final_rpc_vm_state_string(state: VmState) -> Result<String, RpcError> {
    // Final RPC results must project through the shared neo-vm state
    // semantics — local BREAK/NONE debug states are never exposed.
    state
        .final_name()
        .map(str::to_string)
        .ok_or_else(|| internal_error(format!("non-final VM state for RPC result: {state:?}")))
}

pub(crate) fn parse_signers_and_witnesses(
    server: &RpcServer,
    value: Option<&Value>,
) -> Result<(Option<Vec<Signer>>, Option<Vec<Witness>>), RpcError> {
    let Some(token_value) = value else {
        return Ok((None, None));
    };
    if token_value.is_null() {
        return Ok((None, None));
    }
    if !token_value.is_array() {
        return Err(invalid_read_value(
            "Invalid SignersAndWitnesses",
            token_value,
        ));
    }
    let ctx = ConversionContext::new(server.system().settings().address_version);
    let parsed = ParameterConverter::convert::<SignersAndWitnesses>(token_value, &ctx)?;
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

pub(crate) fn canonical_signers_digest(signers: &[Signer]) -> [u8; 32] {
    use neo_primitives::codec::{BinaryWriter, Serializable};

    let mut writer = BinaryWriter::new();
    let _ = writer.write_u32(signers.len() as u32);
    for signer in signers {
        let mut entry = BinaryWriter::new();
        let _ = signer.serialize(&mut entry);
        let bytes = entry.into_bytes();
        let _ = writer.write_u32(bytes.len() as u32);
        let _ = writer.write_bytes(&bytes);
    }
    neo_cryptography::Crypto::sha256(&writer.into_bytes())
}

pub(super) fn build_dynamic_call_script(
    script_hash: UInt160,
    operation: &str,
    parameters: &[ContractParameter],
) -> Result<Vec<u8>, RpcError> {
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
    )?;

    Ok(builder.to_array())
}

pub(crate) fn contract_parameter_to_stack_value(
    parameter: &ContractParameter,
) -> Result<StackValue, RpcError> {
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

/// Local byte ceiling for each independently budgeted response section.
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
) -> Result<Value, RpcError> {
    stack_item_to_json_inner(item, session, None, remaining_budget)
}

pub(super) fn invoke_stack_to_json(
    items: &[StackItem],
    mut session: Option<&mut Session>,
    max_item_size: usize,
    remaining_budget: &mut usize,
) -> Vec<Value> {
    let mut entries: Vec<Value> = Vec::with_capacity(items.len());
    let mut oversized: std::collections::HashMap<(u8, usize), usize> =
        std::collections::HashMap::new();
    let compound_key = |item: &StackItem| match item {
        StackItem::Array(a) => Some((0u8, a.id())),
        StackItem::Struct(s) => Some((1u8, s.id())),
        StackItem::Map(m) => Some((2u8, m.id())),
        _ => None,
    };
    for item in items {
        // Pure scalars can only reduce the budget. Clear cached oversized errors
        // if a mutable buffer or interop interface appears.
        if matches!(item, StackItem::Buffer(_) | StackItem::InteropInterface(_)) {
            oversized.clear();
        } else if let Some(key) = compound_key(item)
            && let Some(&index) = oversized.get(&key)
        {
            entries.push(entries[index].clone());
            continue;
        }
        match invoke_stack_item_to_json(
            item,
            session.as_deref_mut(),
            max_item_size,
            remaining_budget,
        ) {
            Ok(value) => entries.push(value),
            Err(error) => {
                if *remaining_budget != 0
                    && error.message() == "Max size reached."
                    && let Some(key) = compound_key(item)
                {
                    oversized.insert(key, entries.len());
                }
                entries.push(Value::String(format!("error: {}", error.error_message())));
            }
        }
    }
    entries
}

/// InvokeResultJsonSerializer charges the exact item size only on success.
pub(super) fn invoke_stack_item_to_json(
    item: &StackItem,
    session: Option<&mut Session>,
    max_item_size: usize,
    remaining_budget: &mut usize,
) -> Result<Value, RpcError> {
    if *remaining_budget == 0 {
        return Err(stack_item_error("Max size reached."));
    }
    let limit = max_item_size.min(*remaining_budget);
    let mut rendered = render_invoke_stack_item(item, limit).map_err(stack_item_error)?;
    *remaining_budget -= rendered.bytes;
    // Neo v3.11.6 decorates only a successfully rendered top-level iterator.
    // Its handle is outside the item budget, even when sessions are disabled.
    if let StackItem::InteropInterface(iface) = item
        && let Some(iterator) = iface.as_any().downcast_ref::<IteratorInterop>()
        && let Value::Object(obj) = &mut rendered.value
    {
        let id = match session {
            Some(session) => session.register_result_iterator(iterator.id()),
            None => Some(Uuid::new_v4()),
        };
        if let Some(id) = id {
            obj.insert("interface".into(), Value::String("IIterator".into()));
            obj.insert("id".into(), Value::String(id.to_string()));
        }
    }
    Ok(rendered.value)
}

fn stack_item_to_json_inner(
    item: &StackItem,
    session: Option<&mut Session>,
    max_size: Option<usize>,
    remaining_budget: &mut usize,
) -> Result<Value, RpcError> {
    if *remaining_budget == 0 {
        return Err(stack_item_error("Max size reached."));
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
    if let Some(session) = session {
        enrich_interop_interfaces(item, &mut value, session, remaining_budget)?;
    }
    Ok(value)
}

#[cfg(test)]
pub(super) fn stack_item_to_json_limited(
    item: &StackItem,
    session: Option<&mut Session>,
    max_size: usize,
    remaining_budget: &mut usize,
) -> Result<Value, RpcError> {
    stack_item_to_json_inner(item, session, Some(max_size), remaining_budget)
}

fn enrich_interop_interfaces(
    root_item: &StackItem,
    root_value: &mut Value,
    session: &Session,
    remaining_budget: &mut usize,
) -> Result<(), RpcError> {
    let mut work: Vec<(StackItem, &mut Value)> = vec![(root_item.clone(), root_value)];
    while let Some((cur_item, cur_val)) = work.pop() {
        match (cur_item, cur_val) {
            (StackItem::InteropInterface(iface), Value::Object(obj)) => {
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

fn charge_budget_bytes(size: usize, remaining_budget: &mut usize) -> Result<(), RpcError> {
    if size > *remaining_budget {
        *remaining_budget = 0;
        return Err(stack_item_error("Max size reached."));
    }
    *remaining_budget -= size;
    Ok(())
}

pub(super) fn charge_response_budget(
    value: &Value,
    remaining_budget: &mut usize,
) -> Result<(), RpcError> {
    charge_budget_bytes(json_value_size(value), remaining_budget)
}

fn stack_item_error(message: impl Into<String>) -> RpcError {
    RpcError::with_code(-32603, message.into())
}

/// Neo v3.11.6 charges only the complete state Array. A failed event leaves
/// room for later notifications and never consumes the result stack budget.
pub(super) fn invoke_notification_to_json(
    notification: NotifyEventArgs,
    max_item_size: usize,
    remaining_budget: &mut usize,
) -> Result<Value, RpcError> {
    if *remaining_budget == 0 {
        return Err(stack_item_error("Max size reached."));
    }
    let state_item = if notification.is_struct {
        StackItem::from_struct(notification.state)
    } else {
        StackItem::from_array(notification.state)
    };
    let state = invoke_stack_item_to_json(&state_item, None, max_item_size, remaining_budget)?;
    let mut event = Map::with_capacity(3);
    event.insert(
        "eventname".into(),
        Value::String(notification.event_name.into_owned()),
    );
    event.insert(
        "contract".into(),
        Value::String(notification.script_hash.to_string()),
    );
    event.insert("state".into(), state);
    Ok(Value::Object(event))
}

pub(super) struct DiagnosticStorageEntry {
    pub(super) state: String,
    pub(super) key: String,
    pub(super) value: String,
}

pub(super) fn snapshot_diagnostic_storage_changes_budgeted(
    engine: &ApplicationEngine,
    remaining_budget: &mut usize,
) -> Result<Vec<DiagnosticStorageEntry>, RpcError> {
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
        Enter(DiagnosticInvocation, usize),
        Finish {
            hash: UInt160,
            has_calls: bool,
            truncated: bool,
            child_count: usize,
        },
    }

    let mut stack = vec![WorkItem::Enter(root, 1)];
    let mut cut_any = false;
    let mut results: Vec<Value> = Vec::new();

    while let Some(work) = stack.pop() {
        match work {
            WorkItem::Enter(mut node, depth) => {
                if depth == MAX_DIAGNOSTIC_JSON_FRAMES && !node.children.is_empty() {
                    node.truncated = true;
                    cut_any = true;
                    node.children.clear();
                }
                let child_count = node.children.len();
                stack.push(WorkItem::Finish {
                    hash: node.hash,
                    has_calls: node.has_calls,
                    truncated: node.truncated,
                    child_count,
                });
                for child in node.children.drain(..).rev() {
                    stack.push(WorkItem::Enter(child, depth + 1));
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

    let mut tree = results.pop().unwrap_or(Value::Null);
    if cut_any {
        tree["truncated"] = Value::Bool(true);
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_charges_only_complete_state_and_recovers() {
        let render = |state, item, budget: &mut usize| {
            let event = NotifyEventArgs::new_with_optional_container(
                None,
                UInt160::zero(),
                "LongEventName".to_string(),
                state,
            );
            invoke_notification_to_json(event, item, budget)
        };
        let mut budget = 85;
        for cap in [0, 57] {
            assert!(render(vec![StackItem::from_int(42)], cap, &mut budget).is_err());
            assert_eq!(budget, 85);
        }
        let number = render(vec![StackItem::from_int(42)], 58, &mut budget).unwrap();
        assert_eq!(serde_json::to_vec(&number["state"]).unwrap().len(), 58);
        assert_eq!(budget, 27);
        assert!(render(vec![StackItem::from_int(42)], 59, &mut budget).is_err());
        assert_eq!(budget, 27);
        render(vec![], 27, &mut budget).unwrap();
        assert_eq!(budget, 0);
    }

    #[test]
    fn notifications_respect_local_aggregate_ceiling() {
        let event = NotifyEventArgs::new_with_optional_container(
            None,
            UInt160::zero(),
            "Limit".to_string(),
            vec![StackItem::from_array(vec![StackItem::Boolean(false); 480])],
        );
        let mut budget = DEFAULT_RESPONSE_BUDGET_BYTES;
        let mut per_event = 0;
        for i in 0..180 {
            let result = invoke_notification_to_json(event.clone(), 102_400, &mut budget);
            if i == 0 {
                per_event = serde_json::to_vec(&result.as_ref().unwrap()["state"])
                    .unwrap()
                    .len();
            }
            assert_eq!(
                result.is_ok(),
                (i + 1) * per_event <= DEFAULT_RESPONSE_BUDGET_BYTES
            );
        }
        assert!(180 * per_event > DEFAULT_RESPONSE_BUDGET_BYTES);
        assert_eq!(budget, DEFAULT_RESPONSE_BUDGET_BYTES % per_event);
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

    #[test]
    fn test_alternating_oversized_cache() {
        let a = StackItem::from_array(vec![StackItem::from_byte_string(vec![1u8; 64])]);
        let b = StackItem::from_array(vec![StackItem::from_byte_string(vec![2u8; 64])]);
        let items = [a.clone(), b.clone(), a, b];
        let mut budget = 1024;
        let out = invoke_stack_to_json(&items, None, 32, &mut budget);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], out[2]);
        assert_eq!(out[1], out[3]);
        assert!(out[0].as_str().unwrap().contains("Max size reached."));
        assert_eq!(budget, 1024);
    }

    #[test]
    fn invoke_notification_preserves_struct_and_array_type() {
        let mut s_ev = NotifyEventArgs::new_with_optional_container(
            None,
            neo_primitives::UInt160::zero(),
            "Evt".to_string(),
            vec![StackItem::from_int(1)],
        );
        s_ev.is_struct = true;
        let a_ev = NotifyEventArgs::new_with_optional_container(
            None,
            neo_primitives::UInt160::zero(),
            "Evt".to_string(),
            vec![StackItem::from_int(1)],
        );
        let mut budget_s = 1024;
        let mut budget_a = 1024;
        let s_json = invoke_notification_to_json(s_ev, 1024, &mut budget_s).unwrap();
        let a_json = invoke_notification_to_json(a_ev, 1024, &mut budget_a).unwrap();
        assert_eq!(s_json["state"]["type"], "Struct");
        assert_eq!(a_json["state"]["type"], "Array");
        assert_eq!(budget_a - budget_s, 1);
    }
}
