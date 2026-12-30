//! Contract invocation endpoints (`invokefunction` / `invokescript`).
//!
//! Both endpoints are *read-only simulation*: the script is executed against a
//! throwaway snapshot and only the VM result is reported. They never construct
//! a transaction, never call `WalletAccount::create_witness`, and never consult
//! the node wallet, so an open wallet cannot be turned into a signing oracle
//! that bypasses the unified signer service.
//!
//! Signing and broadcasting belong to the wallet RPC endpoints
//! (`sendtoaddress`, `sendfrom`, `sendmany`, `canceltransaction`, ...), which
//! route every signature through the signer runtime so policy, provider
//! selection, quota and durable-operation controls all apply. A caller that
//! wants to invoke *and* sign builds the transaction locally (from the
//! simulation result and the `calculatenetworkfee` response) and submits it
//! through `sendrawtransaction`.

use std::str::FromStr;

use crate::rpc_helpers::{
    decode_read_bytes, expect_base64_param_with_decode_message, required_read_param,
};
use neo_cryptography::Base64;
use neo_primitives::UInt160;
use neo_protocol::payloads::Signer;
use neo_protocol::witness::Witness;
use serde_json::{Map, Value, json};

use crate::diagnostic::Diagnostic;
use crate::rpc_error::RpcError;
use crate::rpc_server::RpcServer;
use crate::session::Session;

use super::helpers::{
    DEFAULT_RESPONSE_BUDGET_BYTES, build_dynamic_call_script, charge_response_budget,
    diagnostic_invocation_opt_to_json, diagnostic_storage_changes_to_json, expect_string_param,
    final_rpc_vm_state_string, invalid_params, invoke_notification_to_json, invoke_stack_to_json,
    parse_contract_parameters, parse_signers_and_witnesses,
    snapshot_diagnostic_storage_changes_budgeted,
};

fn parse_use_diagnostic(arg: Option<&Value>) -> Result<bool, RpcError> {
    match arg {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Number(number)) => number
            .as_f64()
            .map(|v| v != 0.0)
            .ok_or_else(|| invalid_params("useDiagnostic must be a boolean")),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("true") => Ok(true),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("false") => Ok(false),
        _ => Err(invalid_params("useDiagnostic must be a boolean")),
    }
}

/// Runs a dynamically built contract call for simulation only.
///
/// The optional `signers`/`witnesses` are used solely to give the simulated
/// engine a `Runtime.CheckWitness` context; nothing is signed, and the result
/// carries no transaction or signature context.
pub(super) fn invoke_function(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("rpc_invoke_function").entered();

    let script_hash = expect_string_param(params, 0, "invokefunction")?;
    let script_hash = UInt160::from_str(&script_hash)
        .map_err(|err| invalid_params(format!("invalid script hash: {err}")))?;

    let operation = expect_string_param(params, 1, "invokefunction")?;

    tracing::debug!(
        contract = %script_hash,
        operation = %operation,
        "Invoking contract function"
    );

    let parameters = parse_contract_parameters(params.get(2))?;
    let (signers, witnesses) = parse_signers_and_witnesses(server, params.get(3))?;
    let use_diagnostic = parse_use_diagnostic(params.get(4))?;

    let script = build_dynamic_call_script(script_hash, &operation, &parameters)?;
    execute_script(server, script, signers, witnesses, use_diagnostic)
}

/// Runs a caller-supplied script for simulation only.
///
/// See [`invoke_function`]: the optional signers/witnesses only shape the
/// simulated witness context and never produce a signature.
pub(super) fn invoke_script(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("rpc_invoke_script").entered();

    let script = decode_read_bytes(required_read_param(params, 0, "script")?)?;

    tracing::debug!(script_length = script.len(), "Invoking script");

    let (signers, witnesses) = parse_signers_and_witnesses(server, params.get(1))?;
    let use_diagnostic = parse_use_diagnostic(params.get(2))?;

    execute_script(server, script, signers, witnesses, use_diagnostic)
}

/// Runs a caller-supplied script under full diagnostic capture and returns a
/// structured `neodbg-trace-v1` envelope with call tree, storage changes, and
/// extracted NEP-17/NEP-11 transfers (read-only simulation, experimental API).
pub(crate) fn trace_script_with_diagnostic(
    server: &RpcServer,
    script: Vec<u8>,
    signers: Option<Vec<Signer>>,
    witnesses: Option<Vec<Witness>>,
) -> Result<Value, RpcError> {
    if !server.settings().allow_diagnostic {
        return Err(RpcError::access_denied());
    }
    let diagnostic = Diagnostic::new();
    let invoked = execute_script_with_diagnostic(
        server,
        script,
        signers,
        witnesses,
        Some(diagnostic.clone()),
        false,
    )?;
    Ok(build_trace_envelope(invoked, &diagnostic))
}

/// Replays an existing on-chain transaction using its real container metadata
/// and original persisting block header under full diagnostic capture.
pub(crate) fn trace_transaction_replay_with_diagnostic(
    server: &RpcServer,
    tx: neo_protocol::payloads::transaction::Transaction,
    persisting_block: Option<neo_protocol::payloads::block::Block>,
) -> Result<Value, RpcError> {
    if !server.settings().allow_diagnostic {
        return Err(RpcError::access_denied());
    }
    let diagnostic = Diagnostic::new();
    let session = Session::new_for_transaction_replay(
        server.system(),
        tx,
        persisting_block,
        server.settings().max_gas_invoke,
        Some(diagnostic.clone()),
    )?;
    let invoked = render_session_result(server, session, false)?;
    Ok(build_trace_envelope(invoked, &diagnostic))
}

fn build_trace_envelope(invoked: Value, diagnostic: &Diagnostic) -> Value {
    let notifications = invoked
        .get("notifications")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let transfers = crate::debug_trace::extract_transfers_from_notifications(notifications);
    let call_tree = invoked
        .get("diagnostics")
        .and_then(|d| d.get("traces"))
        .cloned()
        .unwrap_or(Value::Null);
    let storage_changes = invoked
        .get("diagnostics")
        .and_then(|d| d.get("storagechanges"))
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    json!({
        "format": "neodbg-trace-v1",
        "state": invoked.get("state").cloned().unwrap_or(Value::Null),
        "gasConsumed": invoked.get("gasconsumed").cloned().unwrap_or(Value::Null),
        "exception": invoked.get("exception").cloned().unwrap_or(Value::Null),
        "callTree": call_tree,
        "storageChanges": storage_changes,
        "flamegraph": diagnostic.flamegraph_json(),
        "transfers": transfers,
        "stack": invoked.get("stack").cloned().unwrap_or_else(|| Value::Array(Vec::new())),
    })
}

pub(super) fn debug_trace_script(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("rpc_debug_trace_script").entered();
    if !server.settings().allow_diagnostic {
        return Err(RpcError::access_denied());
    }

    let script = expect_base64_param_with_decode_message(
        params,
        0,
        "experimental_debugtracescript",
        "invalid script payload",
    )?;
    let (signers, witnesses) = parse_signers_and_witnesses(server, params.get(1))?;
    trace_script_with_diagnostic(server, script, signers, witnesses)
}

fn parse_optional_session_id(arg: Option<&Value>) -> Result<Option<String>, RpcError> {
    let Some(obj) = arg.and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(val) = obj.get("sessionId") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let raw = val
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| invalid_params("sessionId must be a string of 1..=128 bytes"))?;
    Ok(Some(raw.to_string()))
}

fn parse_transfer_amount_bigint(val: &Value) -> Option<num_bigint::BigInt> {
    let ty = val.get("type").and_then(Value::as_str)?;
    match ty {
        "Integer" => {
            let inner = val.get("value")?;
            if let Some(s) = inner.as_str() {
                s.parse::<num_bigint::BigInt>().ok()
            } else {
                inner.as_i64().map(num_bigint::BigInt::from)
            }
        }
        "ByteString" | "Buffer" => {
            let b64 = val.get("value").and_then(Value::as_str)?;
            let bytes = Base64::decode(b64).ok()?;
            if bytes.len() > 32 {
                return None;
            }
            if bytes.is_empty() {
                return Some(num_bigint::BigInt::from(0));
            }
            Some(num_bigint::BigInt::from_signed_bytes_le(&bytes))
        }
        _ => None,
    }
}

fn push_risk(risks: &mut Vec<&'static str>, flag: &'static str) {
    if !risks.contains(&flag) {
        risks.push(flag);
    }
}

fn inspect_simulation_notifications(notifications: &[Value], risks: &mut Vec<&'static str>) -> u64 {
    let mut min_spend_datoshi = 0u64;
    for notif in notifications {
        let Some(obj) = notif.as_object() else {
            push_risk(risks, "notifications_truncated");
            continue;
        };
        if obj.get("eventname").and_then(Value::as_str) != Some("Transfer") {
            continue;
        }
        let Some(values) = obj
            .get("state")
            .and_then(|s| s.get("value"))
            .and_then(Value::as_array)
        else {
            push_risk(risks, "notifications_truncated");
            continue;
        };
        if values.len() != 3 && values.len() != 4 {
            push_risk(risks, "notifications_truncated");
            continue;
        }
        match parse_transfer_amount_bigint(&values[2]) {
            Some(amount) if amount.sign() == num_bigint::Sign::Minus => {
                push_risk(risks, "invalid_transfer_amount");
            }
            Some(amount) => match u64::try_from(&amount) {
                Ok(n) => match min_spend_datoshi.checked_add(n) {
                    Some(total) => min_spend_datoshi = total,
                    None => {
                        min_spend_datoshi = u64::MAX;
                        push_risk(risks, "transfer_amount_overflow");
                    }
                },
                Err(_) => {
                    min_spend_datoshi = u64::MAX;
                    push_risk(risks, "transfer_amount_overflow");
                }
            },
            None => {
                push_risk(risks, "invalid_transfer_amount");
            }
        }
    }
    min_spend_datoshi
}

/// Protected AI-Agent intent pre-simulation returning human-readable transfer
/// flows, risk flags, and a single-use nonce-bound SHA-256 `simulationTicket`.
pub(super) fn agent_simulate_transaction(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    agent_simulate_transaction_inner(server, params, true)
}

/// Read-only simulation preview (e.g. MCP) that never registers a ticket in [`PolicyVault`].
#[cfg_attr(not(any(feature = "mcp", test)), allow(dead_code))]
pub(crate) fn agent_simulate_transaction_preview(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    agent_simulate_transaction_inner(server, params, false)
}

fn agent_simulate_transaction_inner(
    server: &RpcServer,
    params: &[Value],
    register_ticket: bool,
) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("rpc_agent_simulate_transaction").entered();
    if !server.settings().allow_diagnostic {
        return Err(RpcError::access_denied());
    }
    let script = expect_base64_param_with_decode_message(
        params,
        0,
        "experimental_agentsimulatetransaction",
        "invalid script payload",
    )?;
    let (signers, witnesses) = parse_signers_and_witnesses(server, params.get(1))?;
    let signers_digest = signers
        .as_deref()
        .filter(|list| !list.is_empty())
        .map(super::helpers::canonical_signers_digest);
    let max_fee_datoshi = parse_max_fee_datoshi(params.get(2))?;
    let session_id = parse_optional_session_id(params.get(2))?;
    let traced = {
        let diag = Diagnostic::new();
        let invoked = execute_script_with_diagnostic(
            server,
            script.clone(),
            signers,
            witnesses,
            Some(diag.clone()),
            false,
        )?;
        let notifications = invoked
            .get("notifications")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let transfers = crate::debug_trace::extract_transfers_from_notifications(notifications);
        let state = invoked
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("FAULT")
            .to_string();
        let gas_str = invoked
            .get("gasconsumed")
            .and_then(Value::as_str)
            .unwrap_or("0");
        let gas_datoshi = gas_str.parse::<i64>().unwrap_or(i64::MAX);
        let mut risks: Vec<&'static str> = Vec::new();
        if register_ticket && signers_digest.is_none() {
            push_risk(&mut risks, "missing_signers");
        }
        if state != "HALT" {
            push_risk(&mut risks, "vm_fault");
        }
        if diag.saw_failed_witness_or_transfer() {
            push_risk(&mut risks, "witness_or_transfer_rejected");
        }
        if let Some(limit) = max_fee_datoshi
            && gas_datoshi > limit
        {
            push_risk(&mut risks, "exceeds_declared_max_fee");
        }
        if gas_datoshi >= 10_000_000_000 {
            push_risk(&mut risks, "high_gas_consumption");
        }
        let min_spend_datoshi = inspect_simulation_notifications(notifications, &mut risks);
        let traces = invoked.get("diagnostics").and_then(|d| d.get("traces"));
        if diag.saw_dynamic_script() || traces.is_some_and(trace_contains_dynamic_call) {
            push_risk(&mut risks, "dynamic_script_execution");
        }
        if diag.was_truncated() || traces.is_some_and(trace_contains_truncation) {
            push_risk(&mut risks, "diagnostics_truncated");
        }
        if !transfers.is_empty() {
            let store_cache = server
                .system()
                .try_read_snapshot()
                .map_err(super::helpers::internal_error)?;
            let snapshot = store_cache.data_cache();
            for flag in inspect_transfer_firewall_risks(snapshot, &transfers) {
                push_risk(&mut risks, flag);
            }
        }
        let script_hash = neo_cryptography::Crypto::hash160(&script);
        let summary_json = json!({
            "scriptHash": neo_primitives::UInt160::from(script_hash).to_string(),
            "state": state,
            "gasConsumed": gas_str,
            "transfers": transfers,
            "risks": risks,
        });
        let mut preimage = summary_json.to_string().into_bytes();
        let mut nonce = [0u8; 16];
        neo_primitives::random::fill_bytes(&mut nonce);
        preimage.extend_from_slice(&nonce);
        let ticket_bytes = neo_cryptography::Crypto::sha256(&preimage);
        let approved = risks.is_empty();
        if approved && register_ticket {
            let now_ms = server.policy_vault_now_ms();
            server.policy_vault().register_simulation_ticket(
                ticket_bytes,
                neo_keystore::signing::SimulationTicketRecord {
                    script_hash: neo_primitives::UInt160::from(script_hash),
                    min_fee_datoshi: u64::try_from(gas_datoshi.max(0)).unwrap_or(0),
                    min_spend_datoshi,
                    session_id,
                    signers_digest,
                    expires_at_ms: now_ms
                        .saturating_add(neo_keystore::signing::DEFAULT_SIMULATION_TICKET_TTL_MS),
                },
                now_ms,
            );
        }
        json!({
            "approved": approved,
            "simulationTicket": neo_cryptography::Hex::encode(ticket_bytes),
            "summary": summary_json,
        })
    };
    Ok(traced)
}

/// Executes `script` and renders the VM result.
///
/// # Security
/// This is the only execution path shared by the invocation endpoints and it
/// is deliberately wallet-free: no transaction is built, no witness is
/// produced and `RpcServer::wallet` is never read. Signing lives exclusively in
/// the wallet RPC endpoints behind the unified signer service.
#[tracing::instrument(name = "rpc_execute_script", skip(server, script, signers, witnesses), fields(script_len = script.len(), diagnostic = use_diagnostic))]
fn execute_script(
    server: &RpcServer,
    script: Vec<u8>,
    signers: Option<Vec<Signer>>,
    witnesses: Option<Vec<Witness>>,
    use_diagnostic: bool,
) -> Result<Value, RpcError> {
    if use_diagnostic && !server.settings().allow_diagnostic {
        return Err(RpcError::access_denied());
    }
    let diagnostic = use_diagnostic.then(Diagnostic::new);
    execute_script_with_diagnostic(server, script, signers, witnesses, diagnostic, true)
}

fn execute_script_with_diagnostic(
    server: &RpcServer,
    script: Vec<u8>,
    signers: Option<Vec<Signer>>,
    witnesses: Option<Vec<Witness>>,
    diagnostic: Option<Diagnostic>,
    store_session: bool,
) -> Result<Value, RpcError> {
    if diagnostic.is_some() && !server.settings().allow_diagnostic {
        return Err(RpcError::access_denied());
    }
    if let Some(matched) = server
        .system()
        .tx_firewall()
        .check_script_invocation(&script, neo_primitives::time_provider::unix_millis())
    {
        return Err(RpcError::access_denied().with_data(format!(
            "Script blocked by anomaly firewall ({}): {}",
            matched.target_display, matched.reason
        )));
    }
    let session = Session::new(
        server.system(),
        script,
        signers,
        witnesses,
        server.settings().max_gas_invoke,
        diagnostic,
    )?;
    render_session_result(server, session, store_session)
}

fn render_session_result(
    server: &RpcServer,
    mut session: Session,
    store_session: bool,
) -> Result<Value, RpcError> {
    let settings = server.settings();
    let session_enabled = store_session && server.session_enabled();
    let (
        engine_state,
        system_fee,
        exception_value,
        notifications_snapshot,
        stack_snapshot,
        diagnostics_snapshot,
    ) = {
        let mut engine = session.engine_mut();
        let engine_state = final_rpc_vm_state_string(engine.state())?;
        let system_fee = engine.fee_consumed();
        let exception_value = engine.fault_exception().map_or(Value::Null, |msg| {
            Value::String(normalize_fault_message(msg))
        });
        let diagnostics_snapshot = if let Some(diag) = session.diagnostic() {
            let invocation = diag.invocation_root();
            let mut diag_budget = DEFAULT_RESPONSE_BUDGET_BYTES;
            let traces = diag
                .trace_root_json_budgeted(Some(settings.max_stack_size), &mut diag_budget)
                .map_err(invalid_params)?;
            let storage = snapshot_diagnostic_storage_changes_budgeted(&engine, &mut diag_budget)?;
            Some((invocation, traces, storage))
        } else {
            None
        };
        // Only a retained session (one whose result stack yields an iterator
        // InteropInterface) can expose the completed engine again.
        let keep_session_outputs = session_enabled
            && engine
                .result_stack()
                .iter()
                .any(stack_item_contains_interop);
        let (notifications_snapshot, stack_snapshot) = if keep_session_outputs {
            (
                engine.notifications().to_vec(),
                engine.result_stack().to_vec(),
            )
        } else {
            (engine.take_notifications(), engine.take_result_stack())
        };
        (
            engine_state,
            system_fee,
            exception_value,
            notifications_snapshot,
            stack_snapshot,
            diagnostics_snapshot,
        )
    };
    let gas_consumed = system_fee.to_string();

    let mut result = Map::new();
    result.insert(
        "script".to_string(),
        Value::String(Base64::encode(session.script())),
    );
    result.insert("state".to_string(), Value::String(engine_state));
    result.insert("gasconsumed".to_string(), Value::String(gas_consumed));
    result.insert("exception".to_string(), exception_value);

    // C# `InvokeResultJsonSerializer`: independent bounded budgets for notifications
    // and the result stack; items past the budget emit `"error: Max size reached."`
    // in place without truncating the array or leaking internal error codes.
    let mut notifications_budget = settings
        .max_notifications_size
        .min(DEFAULT_RESPONSE_BUDGET_BYTES);
    let mut stack_budget = settings
        .max_result_stack_size
        .min(DEFAULT_RESPONSE_BUDGET_BYTES);
    let mut diag_response_budget = DEFAULT_RESPONSE_BUDGET_BYTES;

    let notifications = {
        let mut entries = Vec::with_capacity(notifications_snapshot.len());
        for notification in notifications_snapshot {
            match invoke_notification_to_json(
                notification,
                settings.max_item_response_size,
                &mut notifications_budget,
            ) {
                Ok(value) => entries.push(value),
                Err(err) => {
                    entries.push(Value::String(format!("error: {}", err.error_message())));
                }
            }
        }
        entries
    };
    result.insert("notifications".to_string(), Value::Array(notifications));

    let stack_items = invoke_stack_to_json(
        &stack_snapshot,
        session_enabled.then_some(&mut session),
        settings.max_item_response_size,
        &mut stack_budget,
    );
    result.insert("stack".to_string(), Value::Array(stack_items));

    if let Some((invocation_tree, traces_json, storage_entries)) = diagnostics_snapshot {
        // These values are already JSON. Move the trees into the response
        // without serializing and rebuilding every diagnostic node.
        let diag_json = Value::Object(Map::from_iter([
            (
                "invokedcontracts".into(),
                diagnostic_invocation_opt_to_json(invocation_tree),
            ),
            ("traces".into(), traces_json),
            (
                "storagechanges".into(),
                diagnostic_storage_changes_to_json(storage_entries),
            ),
        ]));
        charge_response_budget(&diag_json, &mut diag_response_budget)?;
        result.insert("diagnostics".to_string(), diag_json);
    }

    // No `tx` / `pendingsignature` key is ever produced here. The previous
    // implementation built a transaction, signed it with
    // `WalletAccount::create_witness`, and reported an empty pending list as
    // "signed and complete" — even when the signing preimage could not be
    // derived. Removing the signing path removes that bypass and its failure
    // mode together.

    if session_enabled && session.has_iterators() {
        session.clear_diagnostic();
        // Retain the execution snapshot pin across immediate `traverseiterator`
        // calls for consistent pagination; `purge_expired_sessions` releases
        // pins older than `MAX_SNAPSHOT_READ_PIN_AGE`.
        let session_id = server.store_session(session)?;
        result.insert("session".to_string(), Value::String(session_id.to_string()));
    }

    Ok(Value::Object(result))
}

fn stack_item_contains_interop(item: &neo_vm::StackItem) -> bool {
    match item {
        neo_vm::StackItem::InteropInterface(_) => return true,
        neo_vm::StackItem::Array(_) | neo_vm::StackItem::Struct(_) | neo_vm::StackItem::Map(_) => {}
        _ => return false,
    }
    const MAX_SCAN_STEPS: usize = 4_096;
    let mut visited = std::collections::HashSet::<(u8, usize)>::new();
    let mut work = vec![item.clone()];
    let mut steps = 0usize;

    while let Some(curr) = work.pop() {
        steps += 1;
        if steps > MAX_SCAN_STEPS {
            // Conservatively keep session outputs if graph traversal hits the step bound.
            return true;
        }
        match curr {
            neo_vm::StackItem::InteropInterface(_) => return true,
            neo_vm::StackItem::Array(arr) => {
                if !visited.insert((0, arr.id())) {
                    continue;
                }
                let found = arr.with_items(|items| {
                    for child in items {
                        match child {
                            neo_vm::StackItem::InteropInterface(_) => return true,
                            neo_vm::StackItem::Array(_)
                            | neo_vm::StackItem::Struct(_)
                            | neo_vm::StackItem::Map(_) => work.push(child.clone()),
                            _ => {}
                        }
                    }
                    false
                });
                if found {
                    return true;
                }
            }
            neo_vm::StackItem::Struct(s) => {
                if !visited.insert((1, s.id())) {
                    continue;
                }
                let found = s.with_items(|items| {
                    for child in items {
                        match child {
                            neo_vm::StackItem::InteropInterface(_) => return true,
                            neo_vm::StackItem::Array(_)
                            | neo_vm::StackItem::Struct(_)
                            | neo_vm::StackItem::Map(_) => work.push(child.clone()),
                            _ => {}
                        }
                    }
                    false
                });
                if found {
                    return true;
                }
            }
            neo_vm::StackItem::Map(m) => {
                if !visited.insert((2, m.id())) {
                    continue;
                }
                let found = m.with_items(|entries| {
                    for (k, v) in entries.iter() {
                        for child in [k, v] {
                            match child {
                                neo_vm::StackItem::InteropInterface(_) => return true,
                                neo_vm::StackItem::Array(_)
                                | neo_vm::StackItem::Struct(_)
                                | neo_vm::StackItem::Map(_) => work.push(child.clone()),
                                _ => {}
                            }
                        }
                    }
                    false
                });
                if found {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn parse_max_fee_datoshi(options: Option<&Value>) -> Result<Option<i64>, RpcError> {
    let Some(raw) = options.and_then(|v| v.get("maxFeeDatoshi")) else {
        return Ok(None);
    };
    match raw {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_i64()
            .filter(|&v| v >= 0)
            .map(Some)
            .ok_or_else(|| invalid_params("maxFeeDatoshi must be a non-negative integer")),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|&v| v >= 0)
            .map(Some)
            .ok_or_else(|| {
                invalid_params("maxFeeDatoshi must be a non-negative integer or decimal string")
            }),
        _ => Err(invalid_params(
            "maxFeeDatoshi must be a non-negative integer or decimal string",
        )),
    }
}

fn inspect_transfer_firewall_risks(
    snapshot: &neo_storage::persistence::PersistenceDataCache,
    transfers: &[crate::debug_trace::TraceTransfer],
) -> Vec<&'static str> {
    use neo_execution::native::contract_management::ContractManagement;
    use neo_execution::{GasToken, NeoToken};
    use std::str::FromStr;

    let gas_hash = GasToken::contract_hash();
    let neo_hash = NeoToken::contract_hash();
    let mut risks = Vec::new();
    let mut push_unique = |flag: &'static str| {
        if !risks.contains(&flag) {
            risks.push(flag);
        }
    };

    for transfer in transfers {
        if let Some(to_b64) = &transfer.to
            && let Ok(raw) = neo_cryptography::Base64::decode(to_b64)
            && let Ok(to_hash) = neo_primitives::UInt160::from_bytes(&raw)
            && let Ok(Some(contract)) =
                ContractManagement::get_contract_from_snapshot(snapshot, &to_hash)
        {
            if transfer.token_id_hex.is_none() {
                if contract
                    .manifest
                    .abi
                    .get_method_ref("onNEP17Payment", 3)
                    .is_none()
                {
                    push_unique("recipient_contract_missing_on_nep17_payment");
                }
            } else if contract
                .manifest
                .abi
                .get_method_ref("onNEP11Payment", 4)
                .is_none()
            {
                push_unique("recipient_contract_missing_on_nep11_payment");
            }
        }

        if let Ok(asset_hash) = neo_primitives::UInt160::from_str(&transfer.asset)
            && asset_hash != gas_hash
            && asset_hash != neo_hash
            && let Ok(Some(contract)) =
                ContractManagement::get_contract_from_snapshot(snapshot, &asset_hash)
        {
            let name = contract.manifest.name.trim().to_ascii_lowercase();
            if matches!(name.as_str(), "gas" | "neo" | "gastoken" | "neotoken") {
                push_unique("spoofed_native_token_symbol");
            }
        }
    }

    risks
}

fn trace_contains_dynamic_call(node: &Value) -> bool {
    let mut stack = vec![node];
    while let Some(curr) = stack.pop() {
        if curr.get("type").and_then(Value::as_str) == Some("dynamic") {
            return true;
        }
        if let Some(calls) = curr.get("calls").and_then(Value::as_array) {
            stack.extend(calls);
        }
    }
    false
}

fn trace_contains_truncation(node: &Value) -> bool {
    let mut stack = vec![node];
    while let Some(curr) = stack.pop() {
        if curr.get("truncated").and_then(Value::as_bool) == Some(true) {
            return true;
        }
        if let Some(calls) = curr.get("calls").and_then(Value::as_array) {
            stack.extend(calls);
        }
    }
    false
}

pub(super) fn normalize_fault_message(message: &str) -> String {
    let normalized = crate::application_logs::csharp_fault_exception_message(message);
    crate::application_logs::unwrap_interop_service_error(&normalized).to_string()
}

#[cfg(test)]
mod result_tests {
    use super::*;
    use crate::rpc_server_settings::RpcServerConfig;
    use crate::test_support::test_system;
    use neo_execution::native::ContractManagement;
    use neo_vm::{NotifyEventArgs, OpCode, StackItem};

    #[tokio::test(flavor = "multi_thread")]
    async fn rendering_preserves_iterator_session_outputs() {
        let system = test_system();
        for session_enabled in [false, true] {
            let server = RpcServer::new(
                system.clone(),
                RpcServerConfig {
                    session_enabled,
                    max_stack_size: 0,
                    ..Default::default()
                },
            );
            let mut script = build_dynamic_call_script(
                ContractManagement::contract_hash(),
                "getContractHashes",
                &[],
            )
            .unwrap();
            script.push(OpCode::PUSH1.byte());
            let session = Session::new(
                server.system(),
                script,
                None,
                None,
                server.settings().max_gas_invoke,
                None,
            )
            .unwrap();
            session
                .engine_mut()
                .push_notification(NotifyEventArgs::new_with_optional_container(
                    None,
                    UInt160::zero(),
                    "Probe".to_string(),
                    vec![StackItem::from_int(42)],
                ));
            let result = render_session_result(&server, session, true).unwrap();
            assert_eq!(
                result["notifications"][0]["state"]["value"][0]["value"],
                "42"
            );
            let iterator = &result["stack"][0];
            assert_eq!(iterator["interface"], "IIterator");
            assert!(uuid::Uuid::parse_str(iterator["id"].as_str().unwrap()).is_ok());
            assert!(iterator.get("iterator").is_none());
            assert!(iterator.get("truncated").is_none());
            assert_eq!(result["stack"][1]["value"], "1");
            assert_eq!(result.get("session").is_some(), session_enabled);
            if session_enabled {
                let id = result["session"].as_str().unwrap().parse().unwrap();
                server
                    .with_session_mut(&id, |stored| {
                        let engine = stored.engine();
                        assert_eq!(engine.notifications().len(), 1);
                        assert_eq!(engine.result_stack().len(), 2);
                    })
                    .unwrap();
                assert!(server.terminate_session(&id));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn iterator_ids_follow_successful_top_level_items() {
        let system = test_system();
        let mut script = build_dynamic_call_script(
            ContractManagement::contract_hash(),
            "getContractHashes",
            &[],
        )
        .unwrap();
        script.push(OpCode::DUP.byte());
        for (item, total, handles) in [
            (26, 54, 0),
            (27, 26, 0),
            (27, 27, 1),
            (27, 53, 1),
            (27, 54, 2),
        ] {
            let server = RpcServer::new(
                system.clone(),
                RpcServerConfig {
                    session_enabled: true,
                    max_item_response_size: item,
                    max_result_stack_size: total,
                    ..Default::default()
                },
            );
            let session = Session::new(
                server.system(),
                script.clone(),
                None,
                None,
                server.settings().max_gas_invoke,
                None,
            )
            .unwrap();
            let result = render_session_result(&server, session, true).unwrap();
            let stack = result["stack"].as_array().unwrap();
            assert_eq!(stack.len(), 2);
            for (i, value) in stack.iter().enumerate() {
                if i < handles {
                    assert_eq!(value["interface"], "IIterator");
                    assert!(value["id"].is_string());
                } else {
                    assert_eq!(value, "error: Max size reached.");
                }
            }
            if handles == 2 {
                assert_ne!(stack[0]["id"], stack[1]["id"]);
            }
            assert_eq!(result.get("session").is_some(), handles > 0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessionless_render_keeps_items_after_a_cycle() {
        let server = RpcServer::new(test_system(), RpcServerConfig::default());
        let script = [
            OpCode::NEWARRAY0,
            OpCode::DUP,
            OpCode::DUP,
            OpCode::APPEND,
            OpCode::PUSH1,
            OpCode::RET,
        ]
        .map(OpCode::byte)
        .to_vec();
        let session = Session::new(
            server.system(),
            script,
            None,
            None,
            server.settings().max_gas_invoke,
            None,
        )
        .unwrap();
        let result = render_session_result(&server, session, true).unwrap();
        assert_eq!(result["stack"][0], "error: Circular reference.");
        assert_eq!(result["stack"][1]["value"], "1");
        assert!(result.get("session").is_none());
    }
}

#[cfg(test)]
mod firewall_tests {
    use super::*;
    use crate::debug_trace::TraceTransfer;
    use neo_execution::ContractManagement;
    use neo_execution::contract_state::{ContractState, NefFile};
    use neo_execution::manifest::{ContractAbi, ContractManifest, ContractMethodDescriptor};
    use neo_primitives::{ContractParameterType, UInt160};
    use neo_storage::persistence::PersistenceDataCache;
    use neo_storage::{StorageItem, StorageKey};
    use neo_vm::{BinarySerializer, ExecutionEngineLimits, Interoperable};

    fn seed_contract(snapshot: &PersistenceDataCache, id: i32, hash: UInt160, name: &str) {
        let nef = NefFile::new("fw-test".to_string(), vec![neo_vm::OpCode::RET.byte()]);
        let mut manifest = ContractManifest::new(name.to_string());
        let method = ContractMethodDescriptor::new(
            "noop".to_string(),
            Vec::new(),
            ContractParameterType::Void,
            0,
            false,
        )
        .expect("method");
        manifest.abi = ContractAbi::new(vec![method], Vec::new());
        let state = ContractState::new(id, hash, nef, manifest);
        let bytes = BinarySerializer::serialize(
            &state.to_stack_item().expect("stack item"),
            &ExecutionEngineLimits::default(),
        )
        .expect("serialize");
        snapshot.add(
            StorageKey::new(
                ContractManagement::ID,
                ContractManagement::contract_storage_key(&hash),
            ),
            StorageItem::from_bytes(bytes),
        );
    }

    #[test]
    fn transfer_firewall_flags_missing_payment_callback_and_spoofed_native_symbol() {
        let snapshot = PersistenceDataCache::new(false);
        let bad_recipient = UInt160::from_bytes(&[0x33; 20]).expect("recipient");
        let fake_gas = UInt160::from_bytes(&[0x44; 20]).expect("fake gas");
        seed_contract(&snapshot, 10, bad_recipient, "NoReceiver");
        seed_contract(&snapshot, 11, fake_gas, "GasToken");

        let plain_recipient = UInt160::from_bytes(&[0x55; 20]).expect("plain");
        let safe_transfer = TraceTransfer {
            asset: neo_execution::GasToken::contract_hash().to_string(),
            from: None,
            to: Some(neo_cryptography::Base64::encode(plain_recipient.to_bytes())),
            amount: "100".to_string(),
            token_id_hex: None,
        };
        assert!(inspect_transfer_firewall_risks(&snapshot, &[safe_transfer]).is_empty());

        let risky_nep17 = TraceTransfer {
            asset: fake_gas.to_string(),
            from: None,
            to: Some(neo_cryptography::Base64::encode(bad_recipient.to_bytes())),
            amount: "100".to_string(),
            token_id_hex: None,
        };
        let flags = inspect_transfer_firewall_risks(&snapshot, &[risky_nep17]);
        assert!(flags.contains(&"recipient_contract_missing_on_nep17_payment"));
        assert!(flags.contains(&"spoofed_native_token_symbol"));

        let risky_nep11 = TraceTransfer {
            asset: neo_execution::GasToken::contract_hash().to_string(),
            from: None,
            to: Some(neo_cryptography::Base64::encode(bad_recipient.to_bytes())),
            amount: "1".to_string(),
            token_id_hex: Some("abcd".to_string()),
        };
        assert_eq!(
            inspect_transfer_firewall_risks(&snapshot, &[risky_nep11]),
            vec!["recipient_contract_missing_on_nep11_payment"]
        );
    }

    #[test]
    fn normalize_fault_message_unwraps_interop_wrapper_and_strips_diagnostics() {
        assert_eq!(
            normalize_fault_message(
                "Interop service error: service System.Runtime.Notify, error: Notifications are not allowed in dynamic scripts. [ip=61 opcode=SYSCALL eval_depth=0]"
            ),
            "Notifications are not allowed in dynamic scripts."
        );
        assert_eq!(
            normalize_fault_message(
                "Gas exhausted: used 30, limit 1 [ip=0 opcode=PUSH1 eval_depth=0]"
            ),
            "Insufficient GAS."
        );
        assert_eq!(
            normalize_fault_message(
                "ABORT is executed: rpc-boom [ip=2 opcode=ABORTMSG eval_depth=0]"
            ),
            "ABORTMSG is executed. Reason: rpc-boom"
        );
    }

    #[test]
    fn parse_max_fee_datoshi_accepts_non_negative_ints_and_strings_only() {
        assert_eq!(parse_max_fee_datoshi(None).unwrap(), None);
        assert_eq!(parse_max_fee_datoshi(Some(&json!({}))).unwrap(), None);
        assert_eq!(
            parse_max_fee_datoshi(Some(&json!({"maxFeeDatoshi": null}))).unwrap(),
            None
        );
        assert_eq!(
            parse_max_fee_datoshi(Some(&json!({"maxFeeDatoshi": 0}))).unwrap(),
            Some(0)
        );
        assert_eq!(
            parse_max_fee_datoshi(Some(&json!({"maxFeeDatoshi": 500_000}))).unwrap(),
            Some(500_000)
        );
        assert_eq!(
            parse_max_fee_datoshi(Some(&json!({"maxFeeDatoshi": "1234567"}))).unwrap(),
            Some(1_234_567)
        );
        for bad in [
            json!({"maxFeeDatoshi": -1}),
            json!({"maxFeeDatoshi": "-5"}),
            json!({"maxFeeDatoshi": "abc"}),
            json!({"maxFeeDatoshi": 1.5}),
            json!({"maxFeeDatoshi": true}),
        ] {
            assert_eq!(
                parse_max_fee_datoshi(Some(&bad)).unwrap_err().code(),
                -32602,
                "expected -32602 for {bad}"
            );
        }
    }

    #[test]
    fn test_cyclic_interop_scan() {
        use neo_vm::{ExecutionEngine, OpCode, Script, StackItem, VmOrderedDictionary};

        // 4-byte self-referential array: NEWARRAY0; DUP; DUP; APPEND
        let script = Script::new(
            vec![
                OpCode::NEWARRAY0.byte(),
                OpCode::DUP.byte(),
                OpCode::DUP.byte(),
                OpCode::APPEND.byte(),
            ],
            false,
        )
        .unwrap();
        let mut engine = ExecutionEngine::new(None);
        engine.load_script(script, -1, 0).unwrap();
        assert_eq!(engine.execute(), neo_vm::VmState::HALT);
        assert!(!stack_item_contains_interop(
            engine.result_stack().peek(0).unwrap()
        ));

        // Self-referential map (key 1 -> map itself).
        let map = StackItem::from_map(VmOrderedDictionary::new());
        if let StackItem::Map(ref m) = map {
            m.set(StackItem::from_i64(1), map.clone()).unwrap();
        }
        assert!(!stack_item_contains_interop(&map));

        // 14-level shared DAG of width 16 (no cycles, no interop).
        let mut node = StackItem::from_i64(42);
        for _ in 0..14 {
            let children = vec![node.clone(); 16];
            node = StackItem::from_array(children);
        }
        assert!(!stack_item_contains_interop(&node));

        // Nested interop inside a cyclic container.
        let holder = StackItem::from_array(vec![]);
        let interop = StackItem::from_interface(neo_execution::iterators::IteratorInterop::new(1));
        if let StackItem::Array(ref arr) = holder {
            arr.push(holder.clone()).unwrap();
            arr.push(interop).unwrap();
        }
        assert!(stack_item_contains_interop(&holder));
    }

    #[test]
    fn inspect_simulation_notifications_handles_truncation_bytestring_and_overflow() {
        let mut risks = Vec::new();
        let trunc = vec![Value::String("error: Max size reached.".to_string())];
        assert_eq!(inspect_simulation_notifications(&trunc, &mut risks), 0);
        assert!(risks.contains(&"notifications_truncated"));

        let mut risks2 = Vec::new();
        let bytestring_500 = Base64::encode(500u16.to_le_bytes());
        let notifs = vec![json!({
            "eventname": "Transfer",
            "state": {
                "type": "Array",
                "value": [
                    { "type": "Any", "value": null },
                    { "type": "Any", "value": null },
                    { "type": "ByteString", "value": bytestring_500 }
                ]
            }
        })];
        assert_eq!(inspect_simulation_notifications(&notifs, &mut risks2), 500);
        assert!(risks2.is_empty());

        let mut risks3 = Vec::new();
        let huge = json!([{
            "eventname": "Transfer",
            "state": {
                "type": "Array",
                "value": [
                    { "type": "Any", "value": null },
                    { "type": "Any", "value": null },
                    { "type": "Integer", "value": "340282366920938463463374607431768211456" }
                ]
            }
        }]);
        assert_eq!(
            inspect_simulation_notifications(huge.as_array().unwrap(), &mut risks3),
            u64::MAX
        );
        assert!(risks3.contains(&"transfer_amount_overflow"));

        let mut risks4 = Vec::new();
        let neg = json!([{
            "eventname": "Transfer",
            "state": {
                "type": "Array",
                "value": [
                    { "type": "Any", "value": null },
                    { "type": "Any", "value": null },
                    { "type": "Integer", "value": "-5" }
                ]
            }
        }]);
        let _ = inspect_simulation_notifications(neg.as_array().unwrap(), &mut risks4);
        assert!(risks4.contains(&"invalid_transfer_amount"));

        let mut risks5 = Vec::new();
        let half = json!([
            {
                "eventname": "Transfer",
                "state": {
                    "type": "Array",
                    "value": [
                        { "type": "Any", "value": null },
                        { "type": "Any", "value": null },
                        { "type": "Integer", "value": "10000000000000000000" }
                    ]
                }
            },
            {
                "eventname": "Transfer",
                "state": {
                    "type": "Array",
                    "value": [
                        { "type": "Any", "value": null },
                        { "type": "Any", "value": null },
                        { "type": "Integer", "value": "10000000000000000000" }
                    ]
                }
            }
        ]);
        assert_eq!(
            inspect_simulation_notifications(half.as_array().unwrap(), &mut risks5),
            u64::MAX
        );
        assert!(risks5.contains(&"transfer_amount_overflow"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn simulation_and_trace_do_not_leak_iterator_sessions() {
        use crate::rpc_server_settings::RpcServerConfig;
        use crate::test_support::test_system;
        use neo_execution::native::ContractManagement;

        let server = RpcServer::new(
            test_system(),
            RpcServerConfig {
                session_enabled: true,
                allow_diagnostic: true,
                ..Default::default()
            },
        );
        let script = build_dynamic_call_script(
            ContractManagement::contract_hash(),
            "getContractHashes",
            &[],
        )
        .unwrap();
        let b64 = Base64::encode(&script);
        let _ = trace_script_with_diagnostic(&server, script, None, None).unwrap();
        assert_eq!(server.active_session_count(), 0);
        let _ = agent_simulate_transaction_preview(&server, &[json!(b64), json!([])]).unwrap();
        assert_eq!(server.active_session_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn simulation_catches_deep_dynamic_load_script() {
        use crate::rpc_server_settings::RpcServerConfig;
        use crate::test_support::test_system;
        use neo_vm::{OpCode, ScriptBuilder};

        let server = RpcServer::new(
            test_system(),
            RpcServerConfig {
                allow_diagnostic: true,
                ..Default::default()
            },
        );
        // 24 nested internal CALL frames push depth past MAX_DIAGNOSTIC_JSON_FRAMES,
        // then invoke System.Runtime.LoadScript.
        let mut sb = ScriptBuilder::new();
        for _ in 0..24 {
            sb.emit_opcode(OpCode::CALL);
            sb.emit_raw(&[3]); // jump over RET into next CALL
            sb.emit_opcode(OpCode::RET);
        }
        sb.emit_opcode(OpCode::NEWARRAY0);
        sb.emit_push_int(0); // CallFlags::NONE
        sb.emit_push_byte_array(&[OpCode::PUSH1.byte(), OpCode::RET.byte()]);
        sb.emit_syscall("System.Runtime.LoadScript").unwrap();
        sb.emit_opcode(OpCode::RET);
        let b64 = Base64::encode(sb.into_array());
        let sim = agent_simulate_transaction(&server, &[json!(b64), json!([])]).unwrap();
        assert_eq!(sim["approved"], false);
        let risks = sim["summary"]["risks"].as_array().unwrap();
        assert!(
            risks.iter().any(|r| r == "dynamic_script_execution"),
            "{sim}"
        );
        assert!(risks.iter().any(|r| r == "diagnostics_truncated"), "{sim}");
    }
}
