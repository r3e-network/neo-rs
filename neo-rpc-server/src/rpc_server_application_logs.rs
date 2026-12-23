//! `ApplicationLogs` RPC endpoints (`ApplicationLogs` plugin).

use crate::application_logs::ApplicationLogsService;
use crate::rpc_error::RpcError;
use crate::rpc_helpers::{expect_hex_hash_param, internal_error, invalid_params};
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_execution::native::ledger_contract::{HashOrIndex, LedgerContract};
use neo_primitives::TriggerType;
use serde_json::{Value, json};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, Default)]
struct TraceOptions {
    neodbg: bool,
    replay: bool,
    strict_historical: bool,
}

/// RPC handler provider for `ApplicationLogs` queries (`getapplicationlog`).
#[derive(Debug)]
pub struct RpcServerApplicationLogs;

impl RpcServerApplicationLogs {
    /// Registers the `ApplicationLogs` RPC handlers.
    pub fn register_handlers() -> Vec<RpcHandler> {
        super::rpc_handlers![
            "getapplicationlog" => Self::get_application_log,
            "experimental_debugtracetransaction" => Self::debug_trace_transaction,
            "experimental_debugtraceblock" => Self::debug_trace_block,
        ]
    }

    fn parse_trace_format(params: &[Value]) -> Result<bool, RpcError> {
        match params.get(1) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::String(s))
                if s.eq_ignore_ascii_case("default")
                    || s.eq_ignore_ascii_case("neo-rs-trace-v1") =>
            {
                Ok(false)
            }
            Some(Value::String(s))
                if s.eq_ignore_ascii_case("neodbg")
                    || s.eq_ignore_ascii_case("neodbg-trace-v1") =>
            {
                Ok(true)
            }
            _ => Err(invalid_params("trace format must be 'default' or 'neodbg'")),
        }
    }

    fn parse_trace_options(params: &[Value]) -> Result<TraceOptions, RpcError> {
        let neodbg = Self::parse_trace_format(params)?;
        let (replay, strict_historical) = match params.get(2) {
            None | Some(Value::Null) => (false, false),
            Some(Value::Bool(b)) => (*b, false),
            Some(Value::Object(obj)) => {
                let replay = obj
                    .get("replay")
                    .map(|v| {
                        v.as_bool()
                            .ok_or_else(|| invalid_params("replay option must be a boolean"))
                    })
                    .transpose()?
                    .unwrap_or(false);
                let strict_historical = obj
                    .get("strictHistorical")
                    .map(|v| {
                        v.as_bool().ok_or_else(|| {
                            invalid_params("strictHistorical option must be a boolean")
                        })
                    })
                    .transpose()?
                    .unwrap_or(false);
                (replay, strict_historical)
            }
            _ => {
                return Err(invalid_params(
                    "trace options parameter 3 must be a boolean or object",
                ));
            }
        };
        Ok(TraceOptions {
            neodbg,
            replay,
            strict_historical,
        })
    }

    fn debug_trace_transaction(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let hash = expect_hex_hash_param(params, 0, "experimental_debugtracetransaction")?;
        let opts = Self::parse_trace_options(params)?;
        if opts.replay {
            if !server.settings().allow_diagnostic {
                return Err(RpcError::access_denied());
            }
            if opts.strict_historical {
                return Err(invalid_params(
                    "Exact historical pre-block state is unavailable for replay",
                ));
            }
            let store = server.system().store_cache();
            let ledger = LedgerContract::new();
            let state = ledger
                .get_transaction_state(&store, &hash)
                .map_err(internal_error)?
                .ok_or_else(|| invalid_params("Unknown transaction hash"))?;
            let tx = state.transaction().clone();
            let block_index = state.block_index();
            let current_index = ledger.current_index(&store).unwrap_or(block_index);
            let persisting_block = ledger
                .get_block_hash_by_index(&store, block_index)
                .ok()
                .flatten()
                .and_then(|block_hash| ledger.get_trimmed_block(&store, &block_hash).ok().flatten())
                .map(|trimmed| {
                    let mut block = neo_protocol::payloads::block::Block::new();
                    block.header = trimmed.header;
                    block
                });
            let state_height_mismatch = current_index != block_index;
            let replay =
                crate::smart_contract::invocation::trace_transaction_replay_with_diagnostic(
                    server,
                    tx,
                    persisting_block,
                )?;
            let mut obj = json!({
                "format": if opts.neodbg { "neodbg-trace-v1" } else { "neo-rs-trace-v1" },
                "txHash": hash.to_string(),
                "blockIndex": block_index,
                "currentHeight": current_index,
                "exactHistoricalReplay": false,
                "stateHeightMismatch": state_height_mismatch,
                "replayStateBasis": "current_tip_snapshot",
                "state": replay.get("state").cloned().unwrap_or(Value::Null),
                "gasConsumed": replay.get("gasConsumed").cloned().unwrap_or(Value::Null),
                "exception": replay.get("exception").cloned().unwrap_or(Value::Null),
                "callTree": replay.get("callTree").cloned().unwrap_or(Value::Null),
                "storageChanges": replay.get("storageChanges").cloned().unwrap_or_else(|| json!([])),
                "storageDiffsAvailable": true,
                "flamegraphAvailable": true,
                "flamegraph": replay.get("flamegraph").cloned().unwrap_or(Value::Null),
                "transfers": replay.get("transfers").cloned().unwrap_or_else(|| json!([])),
            });
            if state_height_mismatch && let Some(map) = obj.as_object_mut() {
                map.insert(
                    "warning".to_string(),
                    Value::String(format!(
                        "Replayed original transaction and block header ({block_index}) against current tip state ({current_index}); storage reads may differ from historical execution."
                    )),
                );
            }
            return Ok(obj);
        }
        let service = server
            .system()
            .get_service::<ApplicationLogsService>()
            .map_err(|e| internal_error(e.to_string()))?
            .ok_or_else(|| {
                RpcError::method_not_found().with_data("ApplicationLogs service not available")
            })?;
        let log = service
            .get_transaction_log(&hash)
            .ok_or_else(|| invalid_params("Unknown transaction hash"))?;
        Ok(Self::build_log_trace_payload_with_format(log, opts.neodbg))
    }

    fn debug_trace_block(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let hash = expect_hex_hash_param(params, 0, "experimental_debugtraceblock")?;
        let opts = Self::parse_trace_options(params)?;
        if opts.replay {
            if !server.settings().allow_diagnostic {
                return Err(RpcError::access_denied());
            }
            if opts.strict_historical {
                return Err(invalid_params(
                    "Exact historical pre-block state is unavailable for replay",
                ));
            }
            let store = server.system().store_cache();
            let ledger = LedgerContract::new();
            let block = ledger
                .get_block(&store, HashOrIndex::Hash(hash))
                .map_err(internal_error)?
                .ok_or_else(|| invalid_params("Unknown block hash"))?;
            let block_index = block.header.index();
            let current_index = ledger.current_index(&store).unwrap_or(block_index);
            let mut transactions = Vec::with_capacity(block.transactions.len());
            for tx in &block.transactions {
                let replay = crate::smart_contract::invocation::trace_script_with_diagnostic(
                    server,
                    tx.script().to_vec(),
                    Some(tx.signers().to_vec()),
                    Some(tx.witnesses().to_vec()),
                )?;
                transactions.push(json!({
                    "txHash": tx.hash().to_string(),
                    "state": replay.get("state").cloned().unwrap_or(Value::Null),
                    "gasConsumed": replay.get("gasConsumed").cloned().unwrap_or(Value::Null),
                    "exception": replay.get("exception").cloned().unwrap_or(Value::Null),
                    "callTree": replay.get("callTree").cloned().unwrap_or(Value::Null),
                    "storageChanges": replay.get("storageChanges").cloned().unwrap_or_else(|| json!([])),
                    "flamegraph": replay.get("flamegraph").cloned().unwrap_or(Value::Null),
                    "transfers": replay.get("transfers").cloned().unwrap_or_else(|| json!([])),
                }));
            }
            return Ok(json!({
                "format": if opts.neodbg { "neodbg-trace-v1" } else { "neo-rs-trace-v1" },
                "blockHash": hash.to_string(),
                "blockIndex": block_index,
                "currentHeight": current_index,
                "exactHistoricalReplay": false,
                "replayStateBasis": "current_tip_snapshot",
                "storageDiffsAvailable": true,
                "flamegraphAvailable": true,
                "transactions": transactions,
            }));
        }
        let service = server
            .system()
            .get_service::<ApplicationLogsService>()
            .map_err(|e| internal_error(e.to_string()))?
            .ok_or_else(|| {
                RpcError::method_not_found().with_data("ApplicationLogs service not available")
            })?;
        let log = service
            .get_block_log(&hash)
            .ok_or_else(|| invalid_params("Unknown block hash"))?;
        Ok(Self::build_log_trace_payload_with_format(log, opts.neodbg))
    }

    fn build_log_trace_payload_with_format(log: Value, neodbg: bool) -> Value {
        let mut transfers = Vec::new();
        let mut exceptions = Vec::new();
        let mut total_gas_consumed: i128 = 0;
        let mut execution_count: usize = 0;
        let mut has_fault = false;
        let mut state = "HALT";
        if let Some(executions) = log.get("executions").and_then(Value::as_array) {
            execution_count = executions.len();
            for exec in executions {
                if let Some(vmstate) = exec.get("vmstate").and_then(Value::as_str) {
                    if vmstate == "FAULT" {
                        has_fault = true;
                        state = "FAULT";
                    } else if !has_fault {
                        state = vmstate;
                    }
                }
                if let Some(exc) = exec.get("exception").and_then(Value::as_str) {
                    exceptions.push(exc.to_string());
                }
                if let Some(gas_str) = exec.get("gasconsumed").and_then(Value::as_str)
                    && let Ok(gas) = gas_str.parse::<i128>()
                {
                    total_gas_consumed = total_gas_consumed.saturating_add(gas);
                }
                if let Some(notifs) = exec.get("notifications").and_then(Value::as_array) {
                    transfers.extend(crate::debug_trace::extract_transfers_from_notifications(
                        notifs,
                    ));
                }
            }
        }
        if neodbg {
            return serde_json::json!({
                "format": "neodbg-trace-v1",
                "txHash": log.get("txid").cloned().unwrap_or(Value::Null),
                "blockHash": log.get("blockhash").cloned().unwrap_or(Value::Null),
                "state": state,
                "gasConsumed": total_gas_consumed.to_string(),
                "exceptions": exceptions,
                "callTree": Value::Null,
                "storageDiffs": [],
                "storageDiffsAvailable": false,
                "flamegraphAvailable": false,
                "transfers": transfers,
                "executions": log.get("executions").cloned().unwrap_or_else(|| serde_json::json!([])),
            });
        }
        serde_json::json!({
            "format": "neo-rs-trace-v1",
            "executionCount": execution_count,
            "totalGasConsumed": total_gas_consumed.to_string(),
            "hasFault": has_fault,
            "exceptions": exceptions,
            "storageDiffsAvailable": false,
            "flamegraphAvailable": false,
            "log": log,
            "transfers": transfers,
        })
    }

    fn get_application_log(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let hash = expect_hex_hash_param(params, 0, "getapplicationlog")?;
        let trigger_filter = match params.get(1) {
            None | Some(Value::Null) => None,
            Some(Value::String(v)) if v.is_empty() => None,
            Some(Value::String(v)) => {
                let parsed = TriggerType::from_str(v)
                    .map_err(|_| invalid_params(format!("Invalid trigger type: {v}")))?;
                Some(parsed)
            }
            _ => {
                return Err(invalid_params(
                    "getapplicationlog expects string parameter 2",
                ));
            }
        };

        let service = server
            .system()
            .get_service::<ApplicationLogsService>()
            .map_err(|e| internal_error(e.to_string()))?
            .ok_or_else(|| {
                RpcError::method_not_found().with_data("ApplicationLogs service not available")
            })?;

        let mut raw = service
            .get_block_log(&hash)
            .or_else(|| service.get_transaction_log(&hash))
            .ok_or_else(RpcError::unknown_script_container)?;

        if let Some(filter) = trigger_filter
            && let Value::Object(obj) = &mut raw
            && let Some(Value::Array(executions)) = obj.get_mut("executions")
        {
            executions.retain(|e| {
                e.get("trigger")
                    .and_then(Value::as_str)
                    .and_then(|v| TriggerType::from_str(v).ok())
                    .is_some_and(|exec_trigger| filter.contains(exec_trigger))
            });
        }
        Ok(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{find_handler, test_system};
    use neo_primitives::UInt256;

    #[tokio::test(flavor = "multi_thread")]
    async fn get_application_log_rejects_invalid_trigger_type() {
        let server = RpcServer::new(test_system(), Default::default());
        let handlers = RpcServerApplicationLogs::register_handlers();
        let handler = find_handler(&handlers, "getapplicationlog");

        let params = [
            Value::String(UInt256::zero().to_string()),
            Value::String("NotATrigger".to_string()),
        ];
        let err = (handler.callback())(&server, &params).expect_err("invalid triggerType");
        assert_eq!(err.code(), -32602);

        // C# `LogReader.cs:121-125`: whitespace-only or padded strings are rejected.
        for bad in [" ", " Application "] {
            let params = [
                Value::String(UInt256::zero().to_string()),
                Value::String(bad.to_string()),
            ];
            let err = (handler.callback())(&server, &params).expect_err("padded triggerType");
            assert_eq!(err.code(), -32602);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn get_application_log_without_service_returns_method_not_found() {
        let server = RpcServer::new(test_system(), Default::default());
        let handlers = RpcServerApplicationLogs::register_handlers();
        let handler = find_handler(&handlers, "getapplicationlog");

        let params = [Value::String(UInt256::zero().to_string())];
        let err = (handler.callback())(&server, &params).expect_err("service unavailable");
        assert_eq!(err.code(), -32601);
    }

    #[test]
    fn debug_trace_payload_extracts_transfers_from_persisted_log() {
        let log = serde_json::json!({
            "txid": UInt256::zero().to_string(),
            "executions": [{
                "trigger": "Application",
                "vmstate": "HALT",
                "notifications": [{
                    "contract": "0xd2a4cff31913016155e38e474a2c06d08be276cf",
                    "eventname": "Transfer",
                    "state": {
                        "type": "Array",
                        "value": [
                            { "type": "ByteString", "value": "AAAA" },
                            { "type": "ByteString", "value": "BBBB" },
                            { "type": "Integer", "value": "1000" }
                        ]
                    }
                }]
            }]
        });
        let traced =
            RpcServerApplicationLogs::build_log_trace_payload_with_format(log.clone(), false);
        assert_eq!(traced["format"], "neo-rs-trace-v1");
        assert_eq!(traced["executionCount"], 1);
        assert_eq!(traced["hasFault"], false);
        assert_eq!(traced["storageDiffsAvailable"], false);
        let transfers = traced["transfers"].as_array().expect("transfers array");
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0]["amount"], "1000");

        let neodbg = RpcServerApplicationLogs::build_log_trace_payload_with_format(log, true);
        assert_eq!(neodbg["format"], "neodbg-trace-v1");
        assert_eq!(neodbg["state"], "HALT");
        assert_eq!(neodbg["txHash"], UInt256::zero().to_string());
        assert_eq!(neodbg["transfers"].as_array().expect("transfers").len(), 1);
        assert!(
            RpcServerApplicationLogs::parse_trace_format(&[
                Value::Null,
                Value::String("neodbg".into())
            ])
            .unwrap()
        );
        assert!(
            RpcServerApplicationLogs::parse_trace_format(&[
                Value::Null,
                Value::String("bogus".into())
            ])
            .is_err()
        );

        let handlers = RpcServerApplicationLogs::register_handlers();
        let names: Vec<&str> = handlers
            .iter()
            .map(|h| h.descriptor().name.as_str())
            .collect();
        assert!(names.contains(&"experimental_debugtracetransaction"));
        assert!(names.contains(&"experimental_debugtraceblock"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn debug_trace_replay_options_flamegraph_and_strict_historical_guard() {
        let disabled_server = RpcServer::new(test_system(), Default::default());
        let handlers = RpcServerApplicationLogs::register_handlers();
        let tx_handler = find_handler(&handlers, "experimental_debugtracetransaction");
        let block_handler = find_handler(&handlers, "experimental_debugtraceblock");

        // Diagnostic replay must fail closed with AccessDenied when allow_diagnostic is false.
        let replay_params = [
            Value::String(UInt256::zero().to_string()),
            Value::String("neodbg".into()),
            json!({ "replay": true }),
        ];
        assert_eq!(
            (tx_handler.callback())(&disabled_server, &replay_params)
                .expect_err("replay without allow_diagnostic must fail")
                .code(),
            RpcError::access_denied().code()
        );
        assert_eq!(
            (block_handler.callback())(&disabled_server, &replay_params)
                .expect_err("block replay without allow_diagnostic must fail")
                .code(),
            RpcError::access_denied().code()
        );

        let cfg = crate::RpcServerConfig {
            allow_diagnostic: true,
            ..Default::default()
        };
        let server = RpcServer::new(test_system(), cfg);

        // strictHistorical must fail closed honestly when pre-block snapshots are absent.
        let strict_params = [
            Value::String(UInt256::zero().to_string()),
            Value::String("neodbg".into()),
            json!({ "replay": true, "strictHistorical": true }),
        ];
        let err = (tx_handler.callback())(&server, &strict_params)
            .expect_err("strict historical replay must fail closed");
        assert_eq!(err.code(), -32602);
        let detail = err.data().unwrap_or("");
        assert!(
            detail.contains("historical") || detail.contains("Historical"),
            "unexpected error detail: {detail:?}"
        );

        // Invalid replay option type fails cleanly.
        assert!(
            RpcServerApplicationLogs::parse_trace_options(&[
                Value::Null,
                Value::Null,
                Value::String("yes".into())
            ])
            .is_err()
        );
        let opts = RpcServerApplicationLogs::parse_trace_options(&[
            Value::Null,
            Value::String("neodbg".into()),
            Value::Bool(true),
        ])
        .expect("bool replay option");
        assert!(opts.neodbg && opts.replay && !opts.strict_historical);

        // Live trace emits real opcode + syscall flamegraph counts.
        let mut sb = neo_vm::ScriptBuilder::new();
        sb.emit_syscall("System.Runtime.Platform").expect("syscall");
        sb.emit_opcode(neo_vm::OpCode::DROP);
        sb.emit_opcode(neo_vm::OpCode::PUSH1);
        sb.emit_opcode(neo_vm::OpCode::RET);
        let traced = crate::smart_contract::invocation::trace_script_with_diagnostic(
            &server,
            sb.to_array(),
            None,
            None,
        )
        .expect("trace script");
        assert_eq!(traced["format"], "neodbg-trace-v1");
        assert_eq!(traced["state"], "HALT");
        let fg = &traced["flamegraph"];
        assert!(fg["totalOpcodes"].as_u64().unwrap() >= 4);
        assert_eq!(fg["totalSyscalls"].as_u64().unwrap(), 1);
        assert!(
            fg["syscallBreakdown"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["syscall"] == "System.Runtime.Platform" && e["count"] == 1)
        );
    }
}
