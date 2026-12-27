//! Project chain data without exposing scripts, stacks or operator notes.

use super::{BALANCES, STATUS, TRANSFER_RANGE, TRANSFERS, VALIDATE};
use crate::ServerRpcError as RpcError;
use crate::application_logs::ApplicationLogsService;
use crate::mcp::wrap_untrusted_onchain_value;
use crate::rpc_helpers::internal_error;
use neo_primitives::UInt256;
use serde_json::{Value, json};

const MAX_BYTES: usize = 1024 * 1024;

// Measure the escaped MCP text without allocating a second copy. The transport
// also bounds the complete envelope, including the caller's request ID.
struct Budget(usize);

impl std::io::Write for Budget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let escapes = bytes.iter().filter(|&&b| matches!(b, b'"' | b'\\')).count();
        self.0 = self
            .0
            .checked_sub(bytes.len() + escapes)
            .ok_or_else(|| std::io::Error::other("agent output limit"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn bounded(value: &Value) -> Result<(), RpcError> {
    serde_json::to_writer(Budget(MAX_BYTES), value).map_err(|_| {
        RpcError::new(
            super::RESULT_TOO_LARGE,
            "Exchange result exceeds 1 MiB. Narrow the request.",
            None,
        )
    })
}

fn tag(value: &mut Value, field: &str) {
    if let Some(entry) = value.get_mut(field) {
        *entry = if entry.is_string() {
            wrap_untrusted_onchain_value(field, entry)
        } else {
            Value::Null
        };
    }
}

fn trigger(event: &mut Value) {
    if !matches!(
        event["trigger"].as_str(),
        Some("Application" | "OnPersist" | "PostPersist" | "Verification")
    ) {
        tag(event, "trigger");
    }
}

pub(super) fn receipt(id: &UInt256, mut log: Value) -> Result<Value, RpcError> {
    if crate::exchange_api::transaction_execution(&log).is_none() {
        return Err(internal_error("expected one application execution"));
    }
    let execution = &mut log["executions"][0];
    let incomplete = ApplicationLogsService::notifications_truncated(execution);
    let Some(obj) = execution.as_object_mut() else {
        return Err(internal_error("malformed transaction execution"));
    };
    obj.retain(|key, _| {
        matches!(
            key.as_str(),
            "vmstate" | "trigger" | "gasconsumed" | "exception" | "notifications"
        )
    });
    if incomplete {
        return Err(internal_error("receipt notifications may be incomplete"));
    }
    let state = execution["vmstate"].as_str().and_then(|state| {
        ["HALT", "FAULT"]
            .into_iter()
            .find(|s| s.eq_ignore_ascii_case(state))
    });
    if state == Some("HALT") && !execution["notifications"].is_array() {
        return Err(internal_error("missing HALT notifications"));
    }
    execution["vmstate"] = json!(state);
    if !execution["gasconsumed"]
        .as_str()
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        execution["gasconsumed"] = Value::Null;
    }
    trigger(execution);
    tag(execution, "exception");
    if let Some(events) = execution.get_mut("notifications") {
        let events = events
            .as_array_mut()
            .ok_or_else(|| internal_error("malformed notification list"))?;
        for event in events {
            if !event["contract"]
                .as_str()
                .is_some_and(|s| super::is_hex(s, 40))
                || !event["eventname"].is_string()
            {
                return Err(internal_error("malformed event in transaction receipt"));
            }
            *event = json!({
                "contract": event["contract"],
                "eventname": wrap_untrusted_onchain_value("eventname", &event["eventname"]),
            });
        }
    }
    Ok(json!({"txid":id.to_string(),"executions":log["executions"].take()}))
}

fn tag_transfers(block: &mut Value) {
    for key in ["nep17_transfers", "nep11_transfers"] {
        for event in block[key].as_array_mut().into_iter().flatten() {
            trigger(event);
        }
    }
}

pub(super) fn finish(name: &str, network: u32, mut value: Value) -> Result<Value, RpcError> {
    value["network_magic"] = json!(network);
    match name {
        STATUS => tag(&mut value, "exception"),
        VALIDATE => {
            if let Some(obj) = value.as_object_mut() {
                obj.remove("firewall_reason");
            }
            let trial = &mut value["simulation"];
            if trial.is_object() {
                tag(trial, "exception");
                // Keep the RPC's typed evidence. A local deadline is not a contract fault.
                trial["execution_outcome"] = if trial["timed_out"] == true
                    || (trial["rpc_gas_capped"] == true && trial["vmstate"] == "FAULT")
                {
                    json!("unknown")
                } else {
                    trial["vmstate"].clone()
                };
            }
        }
        BALANCES => {
            for account in value["accounts"].as_array_mut().into_iter().flatten() {
                for row in account["balance"].as_array_mut().into_iter().flatten() {
                    tag(row, "name");
                    tag(row, "symbol");
                }
            }
        }
        TRANSFERS => tag_transfers(&mut value),
        TRANSFER_RANGE => {
            for block in value["blocks"].as_array_mut().into_iter().flatten() {
                tag_transfers(block);
            }
        }
        _ => {}
    }
    bounded(&value)?;
    Ok(value)
}
