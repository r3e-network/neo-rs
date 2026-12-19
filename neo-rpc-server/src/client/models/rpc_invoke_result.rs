// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_invoke_result.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{
    object_array, optional_string, parse_object_array_lossy, required_string,
    stack_items_from_json_field, stack_items_to_json,
};
use super::rpc_application_log::RpcNotifyEventArgs;
use super::vm_state_utils::{insert_vm_state_field, parse_vm_state_field};
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_vm::StackValue;
use neo_vm::VmState;
use serde_json::{Map, Value};

/// RPC invoke result matching C# `RpcInvokeResult`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RpcInvokeResult {
    /// The script that was invoked
    pub script: String,

    /// VM execution state
    pub state: VmState,

    /// Gas consumed during execution.
    ///
    /// Kept as the exact wire text: C# nodes report decimals such as
    /// `"0.0984060"` and the Rust node reports fixed-point integer strings, so
    /// no integer type can hold both without loss.
    pub gas_consumed: String,

    /// Stack items after execution
    pub stack: Vec<StackValue>,

    /// Notifications raised by the execution
    pub notifications: Vec<RpcNotifyEventArgs>,

    /// Diagnostic trace (only when the server ran with diagnostics enabled)
    pub diagnostics: Option<RpcInvocationDiagnostics>,

    /// Transaction if available
    pub tx: Option<String>,

    /// Exception message if any
    pub exception: Option<String>,

    /// Session ID if available
    pub session: Option<String>,
}

impl RpcInvokeResult {
    /// Gas consumed as integer system-fee units for an unsigned transaction.
    ///
    /// The Rust node reports gas in integer units; a decimal report (the C#
    /// form) cannot be used as a fee verbatim and is rejected instead of being
    /// truncated.
    pub fn system_fee(&self) -> Result<i64, crate::client::RpcError> {
        self.gas_consumed.parse::<i64>().map_err(|_| {
            crate::client::RpcError::invalid_response(format!(
                "Invalid gas consumed value: {}",
                self.gas_consumed
            ))
        })
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let script = required_string(json, "script")?;

            let state = parse_vm_state_field(json, "state")?;
            let gas_consumed = match json.get("gasconsumed") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Number(number)) => number.to_string(),
                _ => return Err("Missing or invalid 'gasconsumed' field".to_string()),
            };

            let exception = optional_string(json, "exception");

            let session = optional_string(json, "session");

            let tx = optional_string(json, "tx");

            let stack = stack_items_from_json_field(json, "stack");

            let protocol_settings = ProtocolSettings::default_settings();
            let notifications = parse_object_array_lossy(json, "notifications", |obj| {
                RpcNotifyEventArgs::from_json(obj, &protocol_settings).map_err(|e| e.to_string())
            });

            let diagnostics = json
                .get("diagnostics")
                .and_then(Value::as_object)
                .and_then(|obj| RpcInvocationDiagnostics::from_json(obj).ok());

            Ok(Self {
                script,
                state,
                gas_consumed,
                stack,
                notifications,
                diagnostics,
                tx,
                exception,
                session,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }

    /// Converts to JSON
    /// Matches C# `ToJson`
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("script".to_string(), Value::String(self.script.clone()));
        insert_vm_state_field(&mut json, "state", self.state);
        json.insert(
            "gasconsumed".to_string(),
            Value::String(self.gas_consumed.clone()),
        );

        if let Some(exception) = &self.exception
            && !exception.is_empty()
        {
            json.insert("exception".to_string(), Value::String(exception.clone()));
        }

        let stack_json = stack_items_to_json(&self.stack)
            .unwrap_or_else(|_| Value::String("error: recursive reference".to_string()));
        json.insert("stack".to_string(), stack_json);

        if let Some(tx) = &self.tx
            && !tx.is_empty()
        {
            json.insert("tx".to_string(), Value::String(tx.clone()));
        }

        if let Some(session) = &self.session
            && !session.is_empty()
        {
            json.insert("session".to_string(), Value::String(session.clone()));
        }

        if !self.notifications.is_empty() {
            json.insert(
                "notifications".to_string(),
                object_array(&self.notifications, RpcNotifyEventArgs::to_json),
            );
        }

        if let Some(diagnostics) = &self.diagnostics {
            json.insert(
                "diagnostics".to_string(),
                Value::Object(diagnostics.to_json()),
            );
        }

        json
    }
}

wire_serde!(
    RpcInvokeResult,
    RpcInvokeResult::to_json,
    RpcInvokeResult::from_json
);

/// Diagnostic trace of an invocation matching the C# `ApplicationEngine.Diagnostic`
/// shape: the root contract call with its nested calls, plus every storage entry
/// the engine touched.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RpcInvocationDiagnostics {
    /// Root of the call tree; `None` when nothing was invoked.
    ///
    /// Serialized as `invokedcontracts`.
    pub invoked_contracts: Option<RpcInvokedContract>,

    /// Storage entries read or written by the execution.
    ///
    /// Serialized as `storagechanges`.
    pub storage_changes: Vec<RpcStorageChange>,
}

impl RpcInvocationDiagnostics {
    /// Creates from JSON
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let invoked_contracts = match json.get("invokedcontracts") {
                Some(Value::Object(root)) => {
                    Some(RpcInvokedContract::from_json(root).map_err(|e| e.to_string())?)
                }
                _ => None,
            };
            let storage_changes = parse_object_array_lossy(json, "storagechanges", |obj| {
                RpcStorageChange::from_json(obj).map_err(|e| e.to_string())
            });
            Ok(Self {
                invoked_contracts,
                storage_changes,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }

    /// Converts to JSON
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "invokedcontracts".to_string(),
            self.invoked_contracts
                .as_ref()
                .map_or(Value::Null, |root| Value::Object(root.to_json())),
        );
        json.insert(
            "storagechanges".to_string(),
            object_array(&self.storage_changes, RpcStorageChange::to_json),
        );
        json
    }
}

wire_serde!(
    RpcInvocationDiagnostics,
    RpcInvocationDiagnostics::to_json,
    RpcInvocationDiagnostics::from_json
);

/// One node of the diagnostic call tree: the contract and its nested calls (`call`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RpcInvokedContract {
    /// Contract that was called
    pub hash: UInt160,

    /// Contracts this contract called, in call order
    pub call: Vec<RpcInvokedContract>,
}

const MAX_INVOKED_CONTRACT_DEPTH: usize = 64;

impl RpcInvokedContract {
    /// Creates from JSON
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        Self::from_json_with_depth(json, 0).map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }

    fn from_json_with_depth(json: &Map<String, Value>, depth: usize) -> Result<Self, String> {
        if depth >= MAX_INVOKED_CONTRACT_DEPTH {
            return Err(format!(
                "Invoked contract call graph exceeds maximum depth of {MAX_INVOKED_CONTRACT_DEPTH}"
            ));
        }
        let hash_text = required_string(json, "hash")?;
        let hash = UInt160::parse(&hash_text)
            .map_err(|_| format!("Missing or invalid 'hash' field: {hash_text}"))?;
        let call = parse_object_array_lossy(json, "call", |entry| {
            Self::from_json_with_depth(entry, depth + 1)
        });
        Ok(Self { hash, call })
    }

    /// Converts to JSON
    pub fn to_json(&self) -> Map<String, Value> {
        self.to_json_with_depth(0)
    }

    fn to_json_with_depth(&self, depth: usize) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("hash".to_string(), Value::String(self.hash.to_string()));
        if !self.call.is_empty() && depth < MAX_INVOKED_CONTRACT_DEPTH {
            json.insert(
                "call".to_string(),
                object_array(&self.call, |entry| entry.to_json_with_depth(depth + 1)),
            );
        }
        json
    }
}

wire_serde!(
    RpcInvokedContract,
    RpcInvokedContract::to_json,
    RpcInvokedContract::from_json
);

/// One storage entry touched by the execution; `key` and `value` are base64.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RpcStorageChange {
    /// Track state of the entry (e.g. `"Added"`, `"Changed"`)
    pub state: String,

    /// Base64 storage key
    pub key: String,

    /// Base64 storage value
    pub value: String,
}

impl RpcStorageChange {
    /// Creates from JSON
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            Ok(Self {
                state: required_string(json, "state")?,
                key: required_string(json, "key")?,
                value: required_string(json, "value")?,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }

    /// Converts to JSON
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("state".to_string(), Value::String(self.state.clone()));
        json.insert("key".to_string(), Value::String(self.key.clone()));
        json.insert("value".to_string(), Value::String(self.value.clone()));
        json
    }
}

wire_serde!(
    RpcStorageChange,
    RpcStorageChange::to_json,
    RpcStorageChange::from_json
);

/// RPC stack item representation matching C# `RpcStack`
#[derive(Debug, Clone, PartialEq)]
pub struct RpcStack {
    /// Stack item type
    pub item_type: String,

    /// Stack item value
    pub value: Value,
}

impl RpcStack {
    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let item_type = json
                .get("type")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'type' field")?;

            let value = json.get("value").ok_or("Missing 'value' field")?.clone();

            Ok(Self { item_type, value })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }

    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("type".to_string(), Value::String(self.item_type.clone()));
        json.insert("value".to_string(), self.value.clone());
        json
    }
}

wire_serde!(RpcStack, RpcStack::to_json, RpcStack::from_json);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{assert_serde_wire_roundtrip, rpc_case_result};
    use super::*;
    use neo_vm::{StackValue, VmState, stack_value_as_bytes};

    #[test]
    fn invoke_result_roundtrip() {
        let mut stack_item = Map::new();
        stack_item.insert("type".to_string(), Value::String("Boolean".to_string()));
        stack_item.insert("value".to_string(), Value::Bool(true));

        let stack_array = vec![Value::Object(stack_item)];

        let mut json = Map::new();
        json.insert("script".to_string(), Value::String("00".to_string()));
        json.insert("state".to_string(), Value::String("HALT".to_string()));
        json.insert("gasconsumed".to_string(), Value::String("1".to_string()));
        json.insert("stack".to_string(), Value::Array(stack_array));

        let parsed = RpcInvokeResult::from_json(&json).unwrap();
        assert_eq!(parsed.script, "00");
        assert_eq!(parsed.state, VmState::Halt);
        assert_eq!(parsed.gas_consumed, "1");
        assert_eq!(parsed.stack.len(), 1);
        assert_eq!(parsed.stack[0], StackValue::Boolean(true));
    }

    #[test]
    fn invoke_result_keeps_fractional_gas_and_optional_sections() {
        let mut json = Map::new();
        json.insert("script".to_string(), Value::String("00".to_string()));
        json.insert("state".to_string(), Value::String("FAULT".to_string()));
        json.insert(
            "gasconsumed".to_string(),
            Value::String("0.0984060".to_string()),
        );
        json.insert("exception".to_string(), Value::Null);
        json.insert("stack".to_string(), Value::Array(Vec::new()));
        json.insert("session".to_string(), Value::String("s-1".to_string()));

        let mut notification = Map::new();
        notification.insert(
            "contract".to_string(),
            Value::String(UInt160::zero().to_string()),
        );
        notification.insert(
            "eventname".to_string(),
            Value::String("Transfer".to_string()),
        );
        let mut state = Map::new();
        state.insert("type".to_string(), Value::String("Integer".to_string()));
        state.insert("value".to_string(), Value::String("3".to_string()));
        notification.insert("state".to_string(), Value::Object(state));
        let notifications = vec![Value::Object(notification)];
        json.insert("notifications".to_string(), Value::Array(notifications));

        let parsed = RpcInvokeResult::from_json(&json).unwrap();
        assert_eq!(parsed.gas_consumed, "0.0984060");
        assert_eq!(parsed.notifications.len(), 1);
        assert_eq!(parsed.notifications[0].event_name, "Transfer");
        assert!(parsed.diagnostics.is_none());
        assert_eq!(parsed.session.as_deref(), Some("s-1"));
        assert!(parsed.system_fee().is_err(), "decimal gas is not a fee");

        // `to_json` is the serde path, so the session must survive it.
        let rendered = parsed.to_json();
        assert_eq!(
            rendered
                .get("session")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .as_deref(),
            Some("s-1")
        );
        assert_eq!(
            rendered
                .get("gasconsumed")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .as_deref(),
            Some("0.0984060")
        );
        assert_eq!(
            RpcInvokeResult::from_json(&rendered).unwrap(),
            parsed,
            "wire roundtrip"
        );
    }

    #[test]
    fn invoke_result_diagnostics_roundtrip() {
        let mut nested = Map::new();
        nested.insert(
            "hash".to_string(),
            Value::String(UInt160::zero().to_string()),
        );
        let mut root = Map::new();
        root.insert(
            "hash".to_string(),
            Value::String(
                UInt160::parse("0x0bf916d727c75f2e51e1ab2c476304513da59701")
                    .unwrap()
                    .to_string(),
            ),
        );
        let call = vec![Value::Object(nested)];
        root.insert("call".to_string(), Value::Array(call));
        let mut change = Map::new();
        change.insert("state".to_string(), Value::String("Added".to_string()));
        change.insert("key".to_string(), Value::String("a2V5".to_string()));
        change.insert("value".to_string(), Value::String("dmFsdWU=".to_string()));
        let changes = vec![Value::Object(change)];
        let mut diagnostics = Map::new();
        diagnostics.insert("invokedcontracts".to_string(), Value::Object(root));
        diagnostics.insert("storagechanges".to_string(), Value::Array(changes));

        let parsed = RpcInvocationDiagnostics::from_json(&diagnostics).unwrap();
        assert_eq!(parsed.storage_changes.len(), 1);
        assert_eq!(parsed.storage_changes[0].state, "Added");
        let contracts = parsed.invoked_contracts.as_ref().expect("root contract");
        assert_eq!(contracts.call.len(), 1);
        assert!(contracts.call[0].call.is_empty());
        assert_eq!(
            RpcInvocationDiagnostics::from_json(&diagnostics).unwrap(),
            parsed
        );

        // A null call tree is a valid (empty) diagnostics payload.
        let mut empty = Map::new();
        empty.insert("invokedcontracts".to_string(), Value::Null);
        assert!(
            RpcInvocationDiagnostics::from_json(&empty)
                .unwrap()
                .invoked_contracts
                .is_none()
        );
    }

    #[test]
    fn invoke_result_parses_unknown_stack_item_type() {
        let mut stack_item = Map::new();
        stack_item.insert("type".to_string(), Value::String("Unknown".to_string()));
        stack_item.insert("value".to_string(), Value::String("hello".to_string()));

        let stack_array = vec![Value::Object(stack_item)];

        let mut json = Map::new();
        json.insert("script".to_string(), Value::String("00".to_string()));
        json.insert("state".to_string(), Value::String("HALT".to_string()));
        json.insert("gasconsumed".to_string(), Value::String("1".to_string()));
        json.insert("stack".to_string(), Value::Array(stack_array));

        let parsed = RpcInvokeResult::from_json(&json).unwrap();
        assert_eq!(parsed.stack.len(), 1);
        assert_eq!(stack_value_as_bytes(&parsed.stack[0]).unwrap(), b"hello");
    }

    #[test]
    fn invoke_result_stack_array_keeps_lossy_parse_behavior() {
        let mut valid_stack_item = Map::new();
        valid_stack_item.insert("type".to_string(), Value::String("Boolean".to_string()));
        valid_stack_item.insert("value".to_string(), Value::Bool(true));

        let mut malformed_stack_item = Map::new();
        malformed_stack_item.insert("type".to_string(), Value::String("ByteString".to_string()));
        malformed_stack_item.insert("value".to_string(), Value::String("not base64".to_string()));

        let stack_array = vec![
            Value::Object(valid_stack_item),
            Value::Null,
            Value::String("not an object".to_string()),
            Value::Object(malformed_stack_item),
        ];

        let mut json = Map::new();
        json.insert("script".to_string(), Value::String("00".to_string()));
        json.insert("state".to_string(), Value::String("HALT".to_string()));
        json.insert("gasconsumed".to_string(), Value::String("1".to_string()));
        json.insert("stack".to_string(), Value::Array(stack_array));

        let parsed = RpcInvokeResult::from_json(&json).unwrap();
        assert_eq!(parsed.stack, vec![StackValue::Boolean(true)]);
    }

    #[test]
    fn rpc_stack_parses() {
        let mut obj = Map::new();
        obj.insert("type".to_string(), Value::String("Integer".to_string()));
        obj.insert("value".to_string(), Value::String("123".to_string()));
        let parsed = RpcStack::from_json(&obj).unwrap();
        assert_eq!(parsed.item_type, "Integer");
        assert_eq!(parsed.value.as_str().map(str::to_owned).unwrap(), "123");
    }

    #[test]
    fn rpc_stack_to_json_matches_shape() {
        let stack = RpcStack {
            item_type: "Boolean".to_string(),
            value: Value::Bool(true),
        };
        assert_eq!(
            serde_json::to_string(&stack.to_json()).unwrap(),
            "{\"type\":\"Boolean\",\"value\":true}"
        );
    }

    #[test]
    fn invoke_result_to_json_emits_stack_items() {
        let result = RpcInvokeResult {
            script: "00".to_string(),
            state: VmState::Halt,
            gas_consumed: "1".to_string(),
            stack: vec![StackValue::Boolean(true)],
            notifications: Vec::new(),
            diagnostics: None,
            tx: None,
            exception: None,
            session: None,
        };
        let json = result.to_json();
        assert_eq!(
            json.get("state")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .unwrap(),
            "HALT"
        );
        let stack = json
            .get("stack")
            .and_then(|token| token.as_array())
            .expect("stack array");
        assert_eq!(stack.len(), 1);
    }

    #[test]
    fn invoke_result_to_json_handles_circular_stack() {
        let result = RpcInvokeResult {
            script: "00".to_string(),
            state: VmState::Halt,
            gas_consumed: "1".to_string(),
            stack: vec![StackValue::Array(vec![StackValue::Boolean(true)])],
            notifications: Vec::new(),
            diagnostics: None,
            tx: None,
            exception: None,
            session: None,
        };

        let json = result.to_json();
        assert!(
            json.get("stack")
                .and_then(|token| token.as_array())
                .is_some()
        );
    }

    #[test]
    fn invoke_result_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("invokefunctionasync") else {
            return;
        };
        let parsed = RpcInvokeResult::from_json(&expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
        assert_serde_wire_roundtrip::<RpcInvokeResult>("invoke result", &expected);
    }
}
