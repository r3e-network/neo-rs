//! Node-related RPC handlers (port of `RpcServer.Node.cs`).

use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    block_on_rpc, decode_read_base64, internal_error, invalid_params, invalid_read_text,
    invalid_read_value, required_read_param,
};
use crate::rpc_relay;
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_execution::ledger::BlockchainCommand;
use neo_execution::native::LedgerContract;
use neo_p2p::p2p::{PAYLOAD_MAX_SIZE, local_node::LocalNode};
use neo_primitives::VerifyResult;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_protocol::hardfork::Hardfork;
use neo_protocol::payloads::{
    block::Block,
    transaction::{MAX_TRANSACTION_SIZE, Transaction},
};
use neo_system::mempool::tx_firewall::BlacklistMatch;
use serde_json::{Value, json};
use std::sync::Arc;

mod relay;
#[cfg(test)]
mod tests;

/// RPC handler provider for node peer, version, and transaction/block submission methods.
#[derive(Debug)]
pub struct RpcServerNode;

// Only these derived lists are immutable over the life of a NeoSystem.
// Keep them per server so custom networks with the same magic stay isolated.
pub(crate) struct VersionLists {
    hardforks: Vec<VersionFork>,
    committee: Vec<String>,
    capacity: usize,
}

#[derive(serde::Serialize)]
struct VersionFork {
    name: String,
    blockheight: u32,
}

// Use the same field names and order for the Value and direct wire responses.
#[derive(serde::Serialize)]
struct Version<'a> {
    tcpport: u16,
    nonce: u32,
    useragent: &'a str,
    rpc: VersionRpc,
    protocol: VersionProtocol<'a>,
}

#[derive(serde::Serialize)]
struct VersionRpc {
    maxiteratorresultitems: usize,
    sessionenabled: bool,
}

#[derive(serde::Serialize)]
struct VersionProtocol<'a> {
    addressversion: u8,
    network: u32,
    validatorscount: i32,
    msperblock: u64,
    maxtraceableblocks: u32,
    maxvaliduntilblockincrement: u32,
    maxtransactionsperblock: u32,
    memorypoolmaxtransactions: i32,
    initialgasdistribution: u64,
    hardforks: &'a [VersionFork],
    standbycommittee: &'a [String],
    seedlist: &'a [String],
}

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
            let direct = || RpcHandler::new(handler.descriptor().clone(), handler.callback());
            *handler = match handler.descriptor().name.as_str() {
                "getconnectioncount" => direct()
                    .with_raw_callback(Arc::new(Self::get_connection_count_raw))
                    .with_inline_safe(),
                // May wait for a store snapshot even with a cached local node.
                "getversion" => direct().with_raw_callback(Arc::new(Self::get_version_raw)),
                _ => continue,
            };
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
        Self::with_version(server, |version, _| serde_json::to_value(version))
    }

    fn get_version_raw(server: &RpcServer, _params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Self::with_version(server, |version, capacity| {
            let mut bytes = Vec::with_capacity(capacity);
            serde_json::to_writer(&mut bytes, version)?;
            Ok(bytes)
        })
    }

    fn with_version<T>(
        server: &RpcServer,
        encode: impl FnOnce(&Version<'_>, usize) -> serde_json::Result<T>,
    ) -> Result<T, RpcError> {
        let system = server.system();
        let (interval, max_traceable_blocks, max_valid_until_block_increment) =
            system.version_parameters().map_err(internal_error)?;
        let node = Self::fetch_local_node(server)?;
        let protocol = system.settings();
        let settings = server.settings();
        let lists = server.version_lists.get_or_init(|| {
            let hardforks = Hardfork::all()
                .iter()
                .filter_map(|fork| {
                    protocol.hardforks.get(fork).map(|height| VersionFork {
                        name: Self::format_hardfork(*fork),
                        blockheight: *height,
                    })
                })
                .collect();
            let committee: Vec<_> = protocol
                .standby_committee
                .iter()
                .map(ToString::to_string)
                .collect();
            // A size hint only. Custom forks and escaped strings may require more.
            let capacity = 1024
                + committee
                    .iter()
                    .chain(&protocol.seed_list)
                    .map(String::len)
                    .sum::<usize>();
            VersionLists {
                hardforks,
                committee,
                capacity,
            }
        });
        let version = Version {
            tcpport: node.port(),
            nonce: node.nonce,
            useragent: &node.user_agent,
            rpc: VersionRpc {
                maxiteratorresultitems: settings.max_iterator_result_items,
                sessionenabled: settings.session_enabled,
            },
            protocol: VersionProtocol {
                addressversion: protocol.address_version,
                network: protocol.network,
                validatorscount: protocol.validators_count,
                msperblock: interval.as_millis() as u64,
                maxtraceableblocks: max_traceable_blocks,
                maxvaliduntilblockincrement: max_valid_until_block_increment,
                maxtransactionsperblock: protocol.max_transactions_per_block,
                memorypoolmaxtransactions: protocol.memory_pool_max_transactions,
                initialgasdistribution: protocol.initial_gas_distribution,
                hardforks: &lists.hardforks,
                standbycommittee: &lists.committee,
                seedlist: &protocol.seed_list,
            },
        };
        encode(&version, lists.capacity).map_err(internal_error)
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
        let token = required_read_param(params, 0, "base64Tx")?;
        let text = token.as_str().ok_or_else(|| {
            invalid_params("Invalid Transaction Format: Expected Base64-encoded string")
        })?;
        let raw = decode_read_base64(text).ok_or_else(|| {
            invalid_params("Invalid Transaction Format: Expected Base64-encoded string")
        })?;
        // C# RpcServer.Node.cs checks the raw payload length against
        // MaxTransactionSize *before* deserialization and rejects oversize
        // payloads with the -509 invalid-size error.
        if raw.len() > MAX_TRANSACTION_SIZE {
            return Err(
                RpcError::invalid_size().with_data("Transaction size exceeds the maximum allowed.")
            );
        }
        let transaction = Transaction::from_bytes(&raw)
            .map_err(|_| invalid_params("Invalid Transaction Format"))?;
        admit_raw_transaction(server, transaction, raw.len(), "sendrawtransaction")
    }

    fn submit_block(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let token = required_read_param(params, 0, "base64Block")?;
        let text = token
            .as_str()
            .ok_or_else(|| invalid_read_value("Invalid Block Format", token))?;
        let raw = decode_read_base64(text)
            .ok_or_else(|| invalid_read_text("Invalid Block Format", text))?;
        if raw.len() > PAYLOAD_MAX_SIZE {
            return Err(RpcError::invalid_size()
                .with_data("Block payload size exceeds the maximum allowed."));
        }
        let mut reader = MemoryReader::new(&raw);
        let block = <Block as Serializable>::deserialize(&mut reader)
            .map_err(|_| invalid_read_text("Invalid Block Format", text))?;
        if reader.remaining() != 0 {
            return Err(invalid_read_text("Invalid Block Format", text));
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

pub(super) const WITNESS_TIMEOUT_REASON: &str = "witness_timeout";

/// A local witness deadline is specific to these signed bytes. Use the
/// firewall's typed verdict, never an operator-supplied reason or origin.
pub(super) fn witness_retry_after_ms(matched: &BlacklistMatch, now: u64) -> Option<u64> {
    (matched.admission_result() == VerifyResult::UnableToVerify)
        .then(|| matched.expires_at_ms.saturating_sub(now))
}

fn confirmed_during_delay(server: &RpcServer, tx: &Transaction) -> Result<bool, RpcError> {
    let snapshot = server
        .system_ref()
        .try_read_snapshot()
        .map_err(internal_error)?;
    LedgerContract::new()
        .contains_transaction(&snapshot, &tx.hash())
        .map_err(internal_error)
}

fn witness_delay_error(retry_after_ms: u64) -> RpcError {
    // N3 RpcError.data is a string. Keep its wire type and the
    // UnableToVerify code, with only public, machine-readable facts.
    let data = json!({
        "verify_result": "UnableToVerify",
        "reason": WITNESS_TIMEOUT_REASON,
        "retry_after_ms": retry_after_ms
    });
    RpcError::with_code(
        RpcError::verification_failed().code(),
        "Witness verification temporarily deferred on this node",
    )
    .with_data(data.to_string())
}

/// Admission may establish a cooldown after the RPC ingress check. Report
/// that exact verdict on this request without treating it as another hit.
pub(super) fn map_transaction_relay_result(
    server: &RpcServer,
    tx: &Transaction,
    result: neo_p2p::p2p::ports::RelayOutcome,
) -> Result<Value, RpcError> {
    if matches!(
        result.result,
        VerifyResult::LocalFailure | VerifyResult::UnableToVerify
    ) && result.inventory_type == neo_p2p::p2p::InventoryType::Transaction
        && result.hash == tx.hash()
    {
        let now = neo_primitives::time_provider::unix_millis();
        if let Some(delay) = server
            .system_ref()
            .tx_firewall()
            .inspect_transaction(tx, now)
            .and_then(|matched| witness_retry_after_ms(&matched, now))
        {
            if confirmed_during_delay(server, tx)? {
                return Err(RpcError::already_exists().with_data("AlreadyExists"));
            }
            return Err(witness_delay_error(delay));
        }
    }
    rpc_relay::map_relay_result(result)
}

/// Shared firewall, audit, metrics, local-tx tracking, and preverify relay path
/// used by both `sendrawtransaction` and `relay`.
pub(super) fn admit_raw_transaction(
    server: &RpcServer,
    transaction: Transaction,
    size_bytes: usize,
    method_name: &'static str,
) -> Result<Value, RpcError> {
    let tx_hash = transaction.hash();
    let valid_until_block = transaction.valid_until_block();
    let network_fee = transaction.network_fee();
    let system_fee = transaction.system_fee();
    let sender = transaction
        .sender()
        .map_or_else(|| "none".to_string(), |s| s.to_string());
    let client_ip =
        crate::client_identity::current_client_key().unwrap_or_else(|| "local".to_string());
    let now = neo_primitives::time_provider::unix_millis();
    let system = server.system_ref();
    if let Some(matched) = system.tx_firewall().check_transaction(&transaction, now) {
        crate::rpc_server::RPC_TX_REJECTED_TOTAL.inc();
        let retry = witness_retry_after_ms(&matched, now);
        let confirmed = retry.is_some() && confirmed_during_delay(server, &transaction)?;
        let reason = if confirmed {
            "AlreadyExists"
        } else if retry.is_some() {
            WITNESS_TIMEOUT_REASON
        } else {
            &matched.reason
        };
        tracing::warn!(
            target: "neo::rpc::tx_audit",
            method = method_name,
            client_ip = %client_ip,
            tx_hash = %tx_hash,
            sender = %sender,
            valid_until_block,
            network_fee,
            system_fee,
            size_bytes,
            outcome = if confirmed { "rejected" } else { "firewall_blocked" },
            reason,
            "transaction rejected"
        );
        if confirmed {
            return Err(RpcError::already_exists().with_data("AlreadyExists"));
        }
        if let Some(retry_after_ms) = retry {
            return Err(witness_delay_error(retry_after_ms));
        }
        return Err(RpcError::policy_failed().with_data(format!(
            "Transaction blocked by anomaly firewall ({}): {}",
            matched.target_display, matched.reason
        )));
    }
    let relay_result = rpc_relay::with_relay_responder(server, |reply| {
        server
            .system()
            .tx_router_actor()
            .try_enqueue_preverify_from(transaction.clone(), true, Some(reply))
            .map_err(|err| internal_error(err.clone()))
    })?;
    let mapped = map_transaction_relay_result(server, &transaction, relay_result);
    match &mapped {
        Ok(_) => {
            crate::rpc_server::RPC_TX_ACCEPTED_TOTAL.inc();
            server
                .system()
                .track_local_transaction(tx_hash, valid_until_block);
            tracing::info!(
                target: "neo::rpc::tx_audit",
                method = method_name,
                client_ip = %client_ip,
                tx_hash = %tx_hash,
                sender = %sender,
                valid_until_block,
                network_fee,
                system_fee,
                size_bytes,
                outcome = "accepted",
                "transaction accepted"
            );
        }
        Err(err) => {
            crate::rpc_server::RPC_TX_REJECTED_TOTAL.inc();
            tracing::warn!(
                target: "neo::rpc::tx_audit",
                method = method_name,
                client_ip = %client_ip,
                tx_hash = %tx_hash,
                sender = %sender,
                valid_until_block,
                network_fee,
                system_fee,
                size_bytes,
                outcome = "rejected",
                rpc_code = err.code(),
                "transaction rejected"
            );
        }
    }
    mapped
}
