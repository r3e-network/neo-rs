//! `ApplicationLogs` RPC endpoints (`ApplicationLogs` plugin).

use crate::application_logs::ApplicationLogsService;
use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    expect_hex_hash_param, internal_error, invalid_params, invalid_read_text, invalid_read_value,
    required_read_hash,
};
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
        let mut handlers = super::rpc_handlers![
            "getapplicationlog" => Self::get_application_log,
            "experimental_debugtracetransaction" => Self::debug_trace_transaction,
            "experimental_debugtraceblock" => Self::debug_trace_block,
            "experimental_getblockapplicationlogs" => crate::exchange_api::get_block_application_logs,
            "experimental_getblocktransfers" => crate::exchange_api::get_block_transfers,
            "experimental_getblocktransfersrange" => crate::exchange_api::get_block_transfers_range,
        ];
        for handler in &mut handlers {
            if handler.descriptor().name == "getapplicationlog" {
                let current = std::mem::replace(
                    handler,
                    RpcHandler::new(handler.descriptor().clone(), handler.callback()),
                );
                *handler =
                    current.with_raw_callback(std::sync::Arc::new(Self::get_application_log_raw));
            }
        }
        handlers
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
            let store = server
                .system()
                .try_read_snapshot()
                .map_err(internal_error)?;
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
            // Drop the MDBX read snapshot before opening the replay session's snapshot
            // so we never hold nested read transactions on the same thread.
            drop(store);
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
            let store = server
                .system()
                .try_read_snapshot()
                .map_err(internal_error)?;
            let ledger = LedgerContract::new();
            let block = ledger
                .get_block(&store, HashOrIndex::Hash(hash))
                .map_err(internal_error)?
                .ok_or_else(|| invalid_params("Unknown block hash"))?;
            let block_index = block.header.index();
            let current_index = ledger.current_index(&store).unwrap_or(block_index);
            drop(store);
            const MAX_BLOCK_REPLAY_TXS: usize = 64;
            const MAX_BLOCK_REPLAY_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
            const BLOCK_REPLAY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
            if block.transactions.len() > MAX_BLOCK_REPLAY_TXS {
                return Err(invalid_params(format!(
                    "Block replay trace limited to {MAX_BLOCK_REPLAY_TXS} transactions (block has {})",
                    block.transactions.len()
                )));
            }
            let mut persisting_block = neo_protocol::payloads::block::Block::new();
            persisting_block.header = block.header.clone();
            let replay_deadline = std::time::Instant::now() + BLOCK_REPLAY_TIMEOUT;
            let mut remaining_bytes = MAX_BLOCK_REPLAY_RESPONSE_BYTES;
            let mut transactions = Vec::with_capacity(block.transactions.len());
            for tx in &block.transactions {
                if std::time::Instant::now() >= replay_deadline {
                    return Err(RpcError::with_code(
                        -32000,
                        "Block debug replay exceeded aggregate execution deadline",
                    ));
                }
                let replay =
                    crate::smart_contract::invocation::trace_transaction_replay_with_diagnostic(
                        server,
                        tx.clone(),
                        Some(persisting_block.clone()),
                    )?;
                let entry = json!({
                    "txHash": tx.hash().to_string(),
                    "state": replay.get("state").cloned().unwrap_or(Value::Null),
                    "gasConsumed": replay.get("gasConsumed").cloned().unwrap_or(Value::Null),
                    "exception": replay.get("exception").cloned().unwrap_or(Value::Null),
                    "callTree": replay.get("callTree").cloned().unwrap_or(Value::Null),
                    "storageChanges": replay.get("storageChanges").cloned().unwrap_or_else(|| json!([])),
                    "flamegraph": replay.get("flamegraph").cloned().unwrap_or(Value::Null),
                    "transfers": replay.get("transfers").cloned().unwrap_or_else(|| json!([])),
                });
                let entry_bytes = serde_json::to_vec(&entry).map_or(usize::MAX, |b| b.len());
                if entry_bytes > remaining_bytes {
                    return Err(RpcError::with_code(
                        -32000,
                        "Block debug replay exceeded aggregate response size budget",
                    ));
                }
                remaining_bytes -= entry_bytes;
                transactions.push(entry);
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

    fn parse_application_log_request(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<
        (
            neo_primitives::UInt256,
            std::sync::Arc<ApplicationLogsService>,
            Option<TriggerType>,
        ),
        RpcError,
    > {
        let hash = required_read_hash(params, 0, "hash")?;
        let service = server
            .system()
            .get_service::<ApplicationLogsService>()
            .map_err(internal_error)?;
        let trigger_filter = match params.get(1) {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.is_empty() => None,
            Some(value) => {
                let Some(trigger) = value
                    .as_str()
                    // The longest trigger name is Verification. Avoid copying a
                    // potentially large input into the parser's error message.
                    .filter(|text| text.len() <= "Verification".len())
                    .and_then(|text| TriggerType::from_str(text).ok())
                else {
                    // C# LogReader resolves the container first. Only bad filters
                    // need a separate presence check; never read a valid log twice.
                    if let Some(service) = &service
                        && !service.has_application_log(&hash).map_err(internal_error)?
                    {
                        return Err(RpcError::unknown_script_container());
                    }
                    return Err(match value {
                        Value::String(text) => invalid_read_text("Invalid trigger type", text),
                        _ => invalid_read_value("Invalid trigger type", value),
                    });
                };
                Some(trigger)
            }
        };
        let service = service.ok_or_else(|| {
            RpcError::method_not_found().with_data("ApplicationLogs service not available")
        })?;
        Ok((hash, service, trigger_filter))
    }

    fn get_application_log(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let (hash, service, trigger_filter) = Self::parse_application_log_request(server, params)?;
        Self::get_application_log_parsed(&hash, &service, trigger_filter)
    }

    fn get_application_log_parsed(
        hash: &neo_primitives::UInt256,
        service: &ApplicationLogsService,
        trigger_filter: Option<TriggerType>,
    ) -> Result<Value, RpcError> {
        let mut raw = service
            .get_application_log(hash)
            .map_err(internal_error)?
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

    fn get_application_log_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let (hash, service, trigger_filter) = Self::parse_application_log_request(server, params)?;
        if trigger_filter.is_some() {
            let value = Self::get_application_log_parsed(&hash, &service, trigger_filter)?;
            return serde_json::to_vec(&value).map_err(internal_error);
        }
        service
            .get_application_log_raw(&hash)
            .map_err(internal_error)?
            .ok_or_else(RpcError::unknown_script_container)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{find_handler, test_system};
    use neo_primitives::UInt256;
    use neo_storage::persistence::{Store, providers::MemoryStore};
    use std::sync::Arc;

    fn log_server() -> (RpcServer, Arc<MemoryStore>) {
        let node = test_system();
        let store = Arc::new(MemoryStore::new());
        let service = ApplicationLogsService::new(Default::default(), store.clone());
        node.add_service::<ApplicationLogsService, _>(service)
            .unwrap();
        let server = RpcServer::new(node, Default::default());
        (server, store)
    }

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

    #[tokio::test]
    async fn get_application_log_parameters_are_typed_and_bounded() {
        let (server, store) = log_server();
        let call =
            |params: &[Value]| RpcServerApplicationLogs::get_application_log(&server, params);
        let hash = UInt256::zero();
        let id = json!(hash.to_string());
        let mut batch = store.snapshot();
        let writer = Arc::get_mut(&mut batch).unwrap();
        writer
            .put(
                [[0x41].as_slice(), hash.as_byte_slice()].concat(),
                br#"{"executions":[{"trigger":"Application"},{"trigger":"Verification"}]}"#
                    .to_vec(),
            )
            .unwrap();
        writer.try_commit().unwrap();
        drop(batch);

        for (params, detail) in [
            (json!([]), "Required parameter 'hash' is missing"),
            (json!([null, "?"]), "Required parameter 'hash' is missing"),
            (json!(["bad", "?"]), "Invalid UInt256: \"bad\""),
            (json!([true]), "Invalid UInt256: true"),
            (json!([{"x":1}]), r#"Invalid UInt256: {"x":1}"#),
            (json!(["?".repeat(16_384)]), "Invalid UInt256"),
            (json!([id, 0]), "Invalid trigger type: 0"),
            (json!([id, true]), "Invalid trigger type: true"),
            (
                json!([id, " Application "]),
                "Invalid trigger type:  Application ",
            ),
            (json!([id, {}]), "Invalid trigger type: {}"),
            (
                json!([id, ["Application"]]),
                r#"Invalid trigger type: ["Application"]"#,
            ),
            (json!([id, "?".repeat(16_384)]), "Invalid trigger type"),
        ] {
            let err = call(params.as_array().unwrap()).unwrap_err();
            assert_eq!(err.code(), -32602);
            assert_eq!(err.data(), Some(detail));
        }
        let filtered = call(&[id.clone(), json!("application")]).unwrap();
        assert_eq!(filtered["executions"], json!([{"trigger":"Application"}]));
        assert_eq!(
            call(&[id, Value::Null]).unwrap()["executions"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn get_application_log_checks_presence_only_for_invalid_filters() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let (server, store) = log_server();
        let hash = UInt256::zero();
        let id = json!(hash.to_string());
        let snapshots = Arc::new(AtomicUsize::new(0));
        let seen = snapshots.clone();
        store.on_new_snapshot(Box::new(move |_, _| {
            seen.fetch_add(1, SeqCst);
        }));
        let error = |filter| {
            snapshots.store(0, SeqCst);
            let err = RpcServerApplicationLogs::get_application_log(&server, &[id.clone(), filter])
                .unwrap_err();
            assert_eq!(snapshots.load(SeqCst), 1);
            err.code()
        };
        assert_eq!(error(json!("bad")), -105);
        assert_eq!(error(json!(false)), -105);
        // An indexed but unreadable block is still present. Its payload
        // must not be accepted as log data by the normal read path.
        let mut batch = store.snapshot();
        let writer = Arc::get_mut(&mut batch).unwrap();
        writer
            .put(
                [[0x40].as_slice(), hash.as_byte_slice()].concat(),
                b"{bad".to_vec(),
            )
            .unwrap();
        writer.try_commit().unwrap();
        drop(batch);
        assert_eq!(error(json!("bad")), -32602);
        assert_eq!(error(json!("Application")), -105);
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_application_log_falls_back_in_the_original_snapshot() {
        use parking_lot::Mutex;

        let (server, store) = log_server();
        let hash = UInt256::zero();
        let params = [json!(hash.to_string())];
        let key = |prefix| [[prefix].as_slice(), hash.as_byte_slice()].concat();
        let read = || RpcServerApplicationLogs::get_application_log(&server, &params);
        assert_eq!(read().unwrap_err().code(), -105);

        let mut first = store.snapshot();
        let writer = Arc::get_mut(&mut first).unwrap();
        writer.put(key(0x40), b"{bad".to_vec()).unwrap();
        writer.put(key(0x41), br#"{"tx":1}"#.to_vec()).unwrap();
        writer.try_commit().unwrap();
        drop(first);

        // Publish the replacement just after the reader pins its first view.
        // The newer transaction must never win over the newer block.
        let mut next = store.snapshot();
        let writer = Arc::get_mut(&mut next).unwrap();
        writer.put(key(0x40), br#"{"block":2}"#.to_vec()).unwrap();
        writer.put(key(0x41), br#"{"tx":2}"#.to_vec()).unwrap();
        let pending = Mutex::new(Some(next));
        store.on_new_snapshot(Box::new(move |_, _| {
            if let Some(mut next) = pending.lock().take() {
                Arc::get_mut(&mut next).unwrap().try_commit().unwrap();
            }
        }));
        assert_eq!(read().unwrap(), json!({"tx":1}));
        assert_eq!(read().unwrap(), json!({"block":2}));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_application_log_checks_only_the_resolved_container_identity() {
        let (server, store) = log_server();
        let hash = UInt256::from([0xab; 32]);
        let id = hash.to_string();
        let other = UInt256::zero().to_string();
        let read = |block: Option<Value>, tx: Value| {
            let mut batch = store.snapshot();
            let writer = Arc::get_mut(&mut batch).unwrap();
            let key = |prefix| [[prefix].as_slice(), hash.as_byte_slice()].concat();
            if let Some(log) = block {
                writer
                    .put(key(0x40), serde_json::to_vec(&log).unwrap())
                    .unwrap();
            } else {
                writer.delete(key(0x40)).unwrap();
            }
            writer
                .put(key(0x41), serde_json::to_vec(&tx).unwrap())
                .unwrap();
            writer.try_commit().unwrap();
            RpcServerApplicationLogs::get_application_log(&server, &[json!(id)])
        };

        let tx = json!({"txid": id[2..].to_ascii_uppercase(), "blockhash": other});
        let block = json!({"blockhash": id.to_ascii_uppercase(), "txid": other});
        assert_eq!(read(None, tx.clone()).unwrap(), tx);
        assert_eq!(read(Some(block.clone()), tx.clone()).unwrap(), block);
        for bad in [
            json!({"blockhash": other}),
            json!({"blockhash": false}),
            json!({"txid": id}),
        ] {
            // A decoded but conflicting block must not fall back to the valid tx.
            let err = read(Some(bad), tx.clone()).unwrap_err();
            assert_eq!(err.code(), -32603);
            assert!(!err.to_string().contains(&other));
        }
        for bad in [
            json!({"txid": other, "blockhash": id}),
            json!({"txid": format!("{id}00")}),
            json!({"txid": null, "blockhash": id}),
        ] {
            assert_eq!(read(None, bad).unwrap_err().code(), -32603);
        }
        let legacy = json!({"txid": null, "executions": []});
        assert_eq!(read(None, legacy.clone()).unwrap(), legacy);
        assert_eq!(read(None, tx.clone()).unwrap(), tx);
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

    #[tokio::test(flavor = "multi_thread")]
    async fn get_application_log_raw_matches_dom_path_and_checks_identity() {
        let (server, store) = log_server();
        let handlers = RpcServerApplicationLogs::register_handlers();
        let handler = find_handler(&handlers, "getapplicationlog");
        let raw_cb = handler
            .raw_callback()
            .expect("getapplicationlog raw callback");

        let tx_hash = UInt256::from([0x11; 32]);
        let payload = json!({
            "txid": tx_hash.to_string(),
            "executions": [
                { "trigger": "Application", "vmstate": "HALT", "gasconsumed": "1000", "stack": [], "notifications": [] },
                { "trigger": "OnPersist", "vmstate": "HALT", "gasconsumed": "0", "stack": [], "notifications": [] }
            ]
        });
        let raw_bytes = serde_json::to_vec(&payload).unwrap();
        let compressed =
            neo_primitives::codec::compression::compress_zstd_level(&raw_bytes, 3).unwrap();
        let mut tx_key = vec![0x41];
        tx_key.extend_from_slice(tx_hash.as_byte_slice());
        // Write a malformed block log at the same hash to verify raw path falls back to tx log identically.
        let mut blk_key = vec![0x40];
        blk_key.extend_from_slice(tx_hash.as_byte_slice());
        {
            let mut snap = store.snapshot();
            let s = Arc::get_mut(&mut snap).unwrap();
            s.put(blk_key, b"{corrupt".to_vec()).unwrap();
            s.put(tx_key, compressed).unwrap();
            s.commit();
        }

        let params = [Value::String(tx_hash.to_string())];
        let dom = (handler.callback())(&server, &params).expect("dom log");
        let raw = raw_cb(&server, &params).expect("raw log");
        assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), dom);

        // Filtered read falls back cleanly and matches DOM result.
        let filtered_params = [
            Value::String(tx_hash.to_string()),
            Value::String("Application".into()),
        ];
        let dom_filtered = (handler.callback())(&server, &filtered_params).expect("dom filtered");
        let raw_filtered = raw_cb(&server, &filtered_params).expect("raw filtered");
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_filtered).unwrap(),
            dom_filtered
        );

        // Identity conflict must fail on both paths.
        let bad_hash = UInt256::from([0x22; 32]);
        let mut bad_key = vec![0x41];
        bad_key.extend_from_slice(bad_hash.as_byte_slice());
        {
            let mut snap = store.snapshot();
            let s = Arc::get_mut(&mut snap).unwrap();
            s.put(
                bad_key,
                serde_json::to_vec(&json!({ "txid": tx_hash.to_string(), "executions": [] }))
                    .unwrap(),
            )
            .unwrap();
            s.commit();
        }
        let bad_params = [Value::String(bad_hash.to_string())];
        assert!((handler.callback())(&server, &bad_params).is_err());
        assert!(raw_cb(&server, &bad_params).is_err());
    }
}
