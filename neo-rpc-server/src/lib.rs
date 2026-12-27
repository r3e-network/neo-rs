#![forbid(unsafe_code)]
//! RPC Server implementation
//!
//! This crate provides the JSON-RPC server for Neo N3 nodes.
//! Previously implemented as a plugin, then integrated into neo-rpc; Phase 2
//! S5 extracted it into a standalone crate together with the RPC-owned
//! `application_logs` and `tokens_tracker` subsystems. The historical
//! `neo_rpc::server::*` paths remain available through the `neo-rpc` facade.

#[cfg(feature = "admin")]
pub mod admin;
/// Bounded exchange reads exposed by the optional local agent server.
#[cfg(feature = "mcp")]
pub mod agent_exchange;
pub mod application_logs;
mod client_identity;
/// Structured transaction/block trace and `.neodbg`-compatible export builder.
pub mod debug_trace;
mod diagnostic;
mod exchange_api;
pub use exchange_api::{TransactionReceipt, checked_block, read_transaction_receipt};
/// Read-only Model Context Protocol (MCP) JSON-RPC 2.0 handler.
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod middleware;
/// JSON-RPC parameter model types (`Address`, block identifiers, contract identifiers, signers/witnesses).
pub mod model;
/// OpenAPI v3.1 specification and `/llms.txt` discovery descriptors.
pub mod openapi;
mod parameter_converter;
mod routes;
mod rpc_error;
mod rpc_handler_macros;
pub mod rpc_helpers;
mod rpc_relay;
mod rpc_server;
mod rpc_server_application_logs;
mod rpc_server_blockchain;
mod rpc_server_node;
mod rpc_server_oracle;
mod rpc_server_privacy;
mod rpc_server_settings;
mod rpc_server_state;
mod rpc_server_state_reads;
mod rpc_server_tokens_tracker;
mod rpc_server_utilities;
mod rpc_server_wallet;
mod rpc_tls;
mod rpc_transport;
mod runtime_bridge;
pub mod serialization;
mod session;
pub mod smart_contract;
#[cfg(test)]
mod test_support;
pub mod tokens_tracker;
/// Enterprise HMAC-SHA256 signed webhook envelopes and replay verification.
pub mod webhook;
pub mod ws;

// Public exports
pub use crate::runtime_bridge::{BlockOnError, block_on_send};
pub use rpc_error::RpcError as ServerRpcError;
pub(crate) use rpc_handler_macros::rpc_handlers;
pub use rpc_server::{
    RpcCallback, RpcHandler, RpcMethodDescriptor, RpcRawCallback, RpcServer, RpcSignerRuntime,
};
pub use rpc_server_application_logs::RpcServerApplicationLogs;
pub use rpc_server_blockchain::RpcServerBlockchain;
pub use rpc_server_node::RpcServerNode;
pub use rpc_server_oracle::{OracleResponseSubmitter, OracleSubmissionError, RpcServerOracle};
pub use rpc_server_privacy::{EncryptedTransactionSubmitter, MempoolCiphertext, RpcServerPrivacy};
pub use rpc_server_settings::{
    IpCidr, RpcServerConfig, RpcServerSettings, ip_matches_allowlist, parse_ip_allowlist,
};
pub use rpc_server_state::RpcServerState;
pub use rpc_server_state_reads::RpcServerStateReads;
pub use rpc_server_tokens_tracker::RpcServerTokensTracker;
pub use rpc_server_utilities::{RpcServerUtilities, configure_list_plugins};
pub use rpc_server_wallet::{RpcServerWallet, tx_builder};
pub use rpc_tls::build_tls_config_from_settings;
pub use rpc_transport::{HeavyCallLimiter, OwnedHeavyCallPermit};
pub use session::Session;

// Re-export smart contract handlers
pub use smart_contract::RpcServerSmartContract;

// Re-export WebSocket types
pub use ws::{
    SharedWsEventBridge, WsEvent, WsEventBridge, WsEventType, WsNotification, stack_item_to_ws_json,
};
