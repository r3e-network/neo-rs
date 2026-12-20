//! Node-related RPC handlers (port of `RpcServer.Node.cs`).

use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    block_on_rpc, expect_base64_param_with_decode_message, internal_error, invalid_params,
};
use crate::rpc_relay;
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_execution::ledger::BlockchainCommand;
use neo_p2p::p2p::{PAYLOAD_MAX_SIZE, local_node::LocalNode};
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_protocol::hardfork::Hardfork;
use neo_protocol::payloads::{
    block::Block,
    transaction::{MAX_TRANSACTION_SIZE, Transaction},
};
use serde_json::{Map, Value, json};
use std::sync::Arc;

mod relay;
#[cfg(test)]
mod tests;

/// RPC handler provider for node peer, version, and transaction/block submission methods.
#[derive(Debug)]
pub struct RpcServerNode;

impl RpcServerNode {
    /// Registers the node JSON-RPC handlers.
    pub fn register_handlers() -> Vec<RpcHandler> {
        let mut handlers = super::rpc_handlers![
            "getconnectioncount" => Self::get_connection_count,
            "getpeers" => Self::get_peers,
            "getversion" => Self::get_version,
            "relay" => relay::relay,
            "sendrawtransaction" => Self::send_raw_transaction,
            "submitblock" => Self::submit_block,
        ];
        for handler in &mut handlers {
            match handler.descriptor().name.as_str() {
                "getconnectioncount" => {
                    let current = std::mem::replace(
                        handler,
                        RpcHandler::new(handler.descriptor().clone(), handler.callback()),
                    );
                    *handler = current
                        .with_raw_callback(Arc::new(Self::get_connection_count_raw))
                        .with_inline_safe();
                }
                "getversion" => {
                    let current = std::mem::replace(
                        handler,
                        RpcHandler::new(handler.descriptor().clone(), handler.callback()),
                    );
                    *handler = current.with_inline_safe();
                }
                _ => {}
            }
        }
        handlers
    }

    fn get_connection_count(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Self::with_local_node(server, |node| json!(node.connected_peers_count()))
    }

    fn get_connection_count_raw(
        server: &RpcServer,
        _params: &[Value],
    ) -> Result<Vec<u8>, RpcError> {
        let local = Self::fetch_local_node(server)?;
        Ok(local.connected_peers_count().to_string().into_bytes())
    }

    fn get_peers(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let unconnected_endpoints = block_on_rpc(async {
            server
                .system()
                .unconnected_peers()
                .await
                .map_err(|err| internal_error(err.to_string()))
        })?;

        Self::with_local_node(server, |node| {
            let unconnected: Vec<Value> = unconnected_endpoints
                .into_iter()
                .map(|endpoint| {
                    json!({
                        "address": endpoint.ip().to_string(),
                        "port": endpoint.port(),
                    })
                })
                .collect();

            let connected: Vec<Value> = node
                .remote_snapshots()
                .into_iter()
                .map(|snapshot| {
                    json!({
                        "address": snapshot.remote_address.ip().to_string(),
                        "port": snapshot.listen_tcp_port,
                    })
                })
                .collect();

            let bad: Vec<Value> = node
                .banned_entries()
                .into_iter()
                .map(|entry| {
                    json!({
                        "address": entry.ip.to_string(),
                        "port": 0,
                    })
                })
                .collect();

            json!({
                "unconnected": unconnected,
                "bad": bad,
                "connected": connected,
            })
        })
    }

    fn get_version(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Self::with_local_node(server, |node| {
            let system = server.system();
            let protocol = system.settings();
            let rpc_settings = server.settings();
            let time_per_block_ms = system.time_per_block().as_millis() as u64;
            let max_traceable_blocks = system.max_traceable_blocks();
            let max_valid_until_block_increment = system.max_valid_until_block_increment();

            let mut rpc_info = Map::new();
            rpc_info.insert(
                "maxiteratorresultitems".to_string(),
                json!(rpc_settings.max_iterator_result_items),
            );
            rpc_info.insert(
                "sessionenabled".to_string(),
                Value::Bool(rpc_settings.session_enabled),
            );

            let mut protocol_info = Map::new();
            protocol_info.insert(
                "addressversion".to_string(),
                json!(protocol.address_version),
            );
            protocol_info.insert("network".to_string(), json!(protocol.network));
            protocol_info.insert(
                "validatorscount".to_string(),
                json!(protocol.validators_count),
            );
            protocol_info.insert("msperblock".to_string(), json!(time_per_block_ms));
            protocol_info.insert(
                "maxtraceableblocks".to_string(),
                json!(max_traceable_blocks),
            );
            protocol_info.insert(
                "maxvaliduntilblockincrement".to_string(),
                json!(max_valid_until_block_increment),
            );
            protocol_info.insert(
                "maxtransactionsperblock".to_string(),
                json!(protocol.max_transactions_per_block),
            );
            protocol_info.insert(
                "memorypoolmaxtransactions".to_string(),
                json!(protocol.memory_pool_max_transactions),
            );
            protocol_info.insert(
                "initialgasdistribution".to_string(),
                json!(protocol.initial_gas_distribution),
            );

            // Built from the runtime map. `hardfork_height` is an exhaustive match
            // from neo-config::HardforkHeights onto Hardfork, so a new variant
            // cannot be omitted here without a compile error. The config struct
            // still needs the new field; the match is what forces it to be read.
            let hardforks = Hardfork::all()
                .iter()
                .filter_map(|fork| {
                    protocol.hardforks.get(fork).map(|height| {
                        json!({
                            "name": Self::format_hardfork(*fork),
                            "blockheight": height,
                        })
                    })
                })
                .collect();
            protocol_info.insert("hardforks".to_string(), Value::Array(hardforks));
            let standby_committee = protocol
                .standby_committee
                .iter()
                .map(|member| Value::String(member.to_string()))
                .collect();
            protocol_info.insert(
                "standbycommittee".to_string(),
                Value::Array(standby_committee),
            );
            protocol_info.insert("seedlist".to_string(), json!(protocol.seed_list));

            let mut json = Map::new();
            json.insert("tcpport".to_string(), json!(node.port()));
            json.insert("nonce".to_string(), json!(node.nonce));
            json.insert(
                "useragent".to_string(),
                Value::String(node.user_agent.clone()),
            );
            json.insert("rpc".to_string(), Value::Object(rpc_info));
            json.insert("protocol".to_string(), Value::Object(protocol_info));
            Value::Object(json)
        })
    }

    fn send_raw_transaction(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        // Privacy mode (strictly opt-in) keeps the plaintext endpoint available
        // for compatibility with wallets that cannot encrypt, but warns so
        // operators notice that this submission bypasses content encryption.
        if server.is_privacy_submission_enabled() {
            tracing::warn!(
                target: "neo::rpc",
                "sendrawtransaction received a plaintext transaction while privacy mode is enabled; \
                 prefer sendrawtransactionencrypted"
            );
        }
        let raw = expect_base64_param_with_decode_message(
            params,
            0,
            "sendrawtransaction",
            "Invalid transaction payload",
        )?;
        // C# RpcServer.Node.cs checks the raw payload length against
        // MaxTransactionSize *before* deserialization and rejects oversize
        // payloads with the -509 invalid-size error.
        if raw.len() > MAX_TRANSACTION_SIZE {
            return Err(
                RpcError::invalid_size().with_data("Transaction size exceeds the maximum allowed.")
            );
        }
        let transaction = Transaction::from_bytes(&raw)
            .map_err(|err| invalid_params(format!("Invalid transaction: {err}")))?;
        if let Some(matched) = server
            .system()
            .tx_firewall()
            .check_transaction(&transaction, neo_primitives::time_provider::unix_millis())
        {
            return Err(RpcError::policy_failed().with_data(format!(
                "Transaction blocked by anomaly firewall ({}): {}",
                matched.target_display, matched.reason
            )));
        }
        let relay_result = rpc_relay::with_relay_responder(server, move |reply| {
            server
                .system()
                .tx_router_actor()
                .try_enqueue_preverify_from(transaction, true, Some(reply))
                .map_err(|err| internal_error(err.clone()))
        })?;
        rpc_relay::map_relay_result(relay_result)
    }

    fn submit_block(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let raw = expect_base64_param_with_decode_message(
            params,
            0,
            "submitblock",
            "Invalid block payload",
        )?;
        if raw.len() > PAYLOAD_MAX_SIZE {
            return Err(RpcError::invalid_size()
                .with_data("Block payload size exceeds the maximum allowed."));
        }
        let mut reader = MemoryReader::new(&raw);
        let block = <Block as Serializable>::deserialize(&mut reader)
            .map_err(|err| invalid_params(format!("Invalid block: {err}")))?;
        if reader.remaining() != 0 {
            return Err(invalid_params("Invalid block: trailing bytes"));
        }
        let relay_result = rpc_relay::with_relay_responder(server, |reply| {
            server
                .system()
                .blockchain_handle()
                .try_send(BlockchainCommand::InventoryBlock {
                    block: Arc::new(block),
                    relay: true,
                    sender_id: None,
                    reply: Some(reply),
                })
                .map_err(|err| internal_error(err.clone()))
        })?;
        rpc_relay::map_relay_result(relay_result)
    }

    fn with_local_node<F>(server: &RpcServer, func: F) -> Result<Value, RpcError>
    where
        F: FnOnce(&Arc<LocalNode>) -> Value,
    {
        let local = Self::fetch_local_node(server)?;
        Ok(func(&local))
    }

    fn fetch_local_node(server: &RpcServer) -> Result<Arc<LocalNode>, RpcError> {
        let system = server.system();
        if let Some(local) = system
            .context()
            .local_node_service()
            .map_err(|err| internal_error(err.to_string()))?
        {
            return Ok(local);
        }

        block_on_rpc(async {
            system
                .local_node_state()
                .await
                .map_err(|err| internal_error(err.to_string()))
        })
    }

    fn format_hardfork(fork: Hardfork) -> String {
        format!("{fork:?}").trim_start_matches("Hf").to_string()
    }
}
