//! JSON-RPC differential handler calling `neo-rpc-server` production handlers
//! against an in-memory `NeoSystem` populated identically to C# `RpcOps`.

use crate::{DEFAULT_TIMESTAMP_MS, build_settings_from_req, open_oracle_system};
use neo_cryptography::MerkleTree;
use neo_execution::native::NativeHelpers;
use neo_primitives::UInt256;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block as ExecutionBlock;
use neo_protocol::payloads::{Block, Header, Transaction, Witness};
use neo_rpc_server::{
    RpcServer, RpcServerBlockchain, RpcServerConfig, RpcServerNode, RpcServerSmartContract,
    RpcServerState, RpcServerUtilities, RpcServerWallet,
};
use neo_system::ExecutionMode;
use neo_system::state_service::{StateServiceSettings, UnhandledExceptionPolicy};
use neo_vm::OpCode;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::runtime::Runtime;

pub(crate) fn build_blocks_from_req(
    req: &Value,
    genesis_hash: UInt256,
    settings: &ProtocolSettings,
) -> Result<Vec<(Block, ExecutionBlock)>, String> {
    let mut built_blocks = Vec::new();
    let mut prev_hash = genesis_hash;
    let mut block_index = 1u32;

    if let Some(blocks_arr) = req.get("blocks").and_then(Value::as_array) {
        for b_spec in blocks_arr {
            let timestamp = b_spec
                .get("timestamp")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_TIMESTAMP_MS + u64::from(block_index) * 15_000);
            let primary_index = b_spec
                .get("primary_index")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok())
                .unwrap_or(0);

            let mut txs = Vec::new();
            let mut tx_hashes = Vec::new();
            if let Some(tx_arr) = b_spec.get("txs").and_then(Value::as_array) {
                for t in tx_arr {
                    let tx_bytes = hex::decode(t.as_str().unwrap_or(""))
                        .map_err(|e| format!("bad tx hex: {e}"))?;
                    let mut reader = MemoryReader::new(&tx_bytes);
                    let tx = <Transaction as Serializable>::deserialize(&mut reader)
                        .map_err(|e| format!("tx deserialize: {e}"))?;
                    tx_hashes.push(tx.hash());
                    txs.push(tx);
                }
            }

            let merkle = MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero);
            let mut header = Header::new();
            header.set_version(0);
            header.set_prev_hash(prev_hash);
            header.set_merkle_root(merkle);
            header.set_timestamp(timestamp);
            header.set_nonce(0);
            header.set_index(block_index);
            header.set_primary_index(primary_index);
            header.set_next_consensus(NativeHelpers::get_bft_address(
                &settings.standby_validators(),
            ));
            header.witness = Witness::new_with_scripts(Vec::new(), vec![OpCode::PUSH1.byte()]);
            let payload_block = Block {
                header,
                transactions: txs,
            };
            prev_hash = payload_block.hash();
            let exec_block = payload_block.clone();
            built_blocks.push((payload_block, exec_block));
            block_index += 1;
        }
    }

    Ok(built_blocks)
}

pub(crate) fn handle_rpc_batch(req: &Value, rt: &Runtime) -> Value {
    let (settings, _) = match build_settings_from_req(req) {
        Ok(v) => v,
        Err(e) => return json!({ "harness_error": e }),
    };

    let _guard = rt.enter();
    let emit_state_root = req.get("op").and_then(Value::as_str) == Some("state_rpc_batch");
    let state_settings = emit_state_root.then(|| StateServiceSettings {
        full_state: false,
        path: String::new(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: UnhandledExceptionPolicy::StopPlugin,
    });
    let (system, _tempdir) = match open_oracle_system(req, settings.clone(), state_settings) {
        Ok(s) => s,
        Err(e) => return json!({ "harness_error": e }),
    };

    let genesis_hash = system.genesis_block().hash();
    let mut per_block_meta: Vec<(u32, String)> = vec![(0, genesis_hash.to_string())];

    let built_blocks = match build_blocks_from_req(req, genesis_hash, &settings) {
        Ok(b) => b,
        Err(e) => {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": e });
        }
    };

    for (pb, eb) in built_blocks {
        let h = pb.index();
        let b_hash = pb.hash().to_string();
        if let Err(e) = system.persist_block_with_execution_mode(eb, ExecutionMode::Auto) {
            let _ = rt.block_on(system.shutdown());
            return json!({ "harness_error": format!("persist_block {h}: {e}") });
        }
        per_block_meta.push((h, b_hash));
    }

    let allow_diagnostic = req
        .get("allow_diagnostic")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut rpc_config = RpcServerConfig {
        network: settings.network,
        session_enabled: true,
        allow_diagnostic,
        max_gas_invoke: 20_000_000_000,
        ..RpcServerConfig::default()
    };
    // Ensure rate limiting never interferes inside sequential parity batches.
    rpc_config.max_requests_per_second = 0;

    let mut server = RpcServer::new(Arc::clone(&system), rpc_config);
    server.register_handlers(RpcServerNode::register_handlers());
    server.register_handlers(RpcServerBlockchain::register_handlers());
    server.register_handlers(RpcServerUtilities::register_handlers());
    server.register_handlers(RpcServerSmartContract::register_handlers());
    server.register_handlers(RpcServerWallet::register_handlers());
    if system.state_store().ok().flatten().is_some() {
        server.register_handlers(RpcServerState::register_handlers());
    }

    let mut root_displays: Vec<String> = Vec::with_capacity(per_block_meta.len());
    let per_block_json: Vec<Value> = per_block_meta
        .into_iter()
        .map(|(h, b_hash)| {
            let mut entry = json!({
                "index": h,
                "hash": b_hash,
            });
            if emit_state_root {
                let root_resp = server.dispatch_jsonrpc_call(None, "getstateroot", &[json!(h)]);
                let display = root_resp
                    .get("result")
                    .and_then(|r| r.get("roothash"))
                    .and_then(Value::as_str)
                    .unwrap_or("0x0000000000000000000000000000000000000000000000000000000000000000")
                    .to_string();
                let root_le = display
                    .parse::<UInt256>()
                    .ok()
                    .map_or_else(|| "00".repeat(32), |u| hex::encode(u.to_array()));
                root_displays.push(display);
                entry["state_root"] = json!(root_le);
            }
            entry
        })
        .collect();

    let mut responses = Vec::new();
    if let Some(calls) = req.get("calls").and_then(Value::as_array) {
        for (idx, call) in calls.iter().enumerate() {
            let method = call.get("method").and_then(Value::as_str).unwrap_or("");
            let params: Vec<Value> =
                call.get("params")
                    .and_then(Value::as_array)
                    .map_or_default(|arr| {
                        arr.iter()
                            .map(|v| match v.as_str() {
                                Some(s) => Value::String(resolve_placeholder(
                                    s,
                                    &responses,
                                    &root_displays,
                                )),
                                None => v.clone(),
                            })
                            .collect()
                    });
            let id = json!(idx + 1);
            responses.push(server.dispatch_jsonrpc_call(Some(id), method, &params));
        }
    }

    server.dispose();
    if let Err(e) = rt.block_on(system.shutdown()) {
        return json!({ "harness_error": format!("NeoSystem shutdown: {e}") });
    }

    json!({
        "per_block": per_block_json,
        "responses": responses,
    })
}

fn resolve_placeholder(value: &str, responses: &[Value], roots: &[String]) -> String {
    if let Some(rest) = value.strip_prefix("$ROOT:")
        && let Ok(idx) = rest.parse::<usize>()
        && let Some(r) = roots.get(idx)
    {
        return r.clone();
    }
    if let Some(rest) = value.strip_prefix("$SESSION:")
        && let Ok(idx) = rest.parse::<usize>()
        && let Some(resp) = responses.get(idx)
        && let Some(sid) = resp
            .get("result")
            .and_then(|r| r.get("session"))
            .and_then(Value::as_str)
    {
        return sid.to_string();
    }
    if let Some(rest) = value.strip_prefix("$ITER:")
        && let Ok(idx) = rest.parse::<usize>()
        && let Some(resp) = responses.get(idx)
        && let Some(iter_id) = resp
            .get("result")
            .and_then(|r| r.get("stack"))
            .and_then(|s| s.get(0))
            .and_then(|item| item.get("id"))
            .and_then(Value::as_str)
    {
        return iter_id.to_string();
    }
    value.to_string()
}
