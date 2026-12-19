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
pub mod application_logs;
pub mod client;
mod client_identity;
/// Structured transaction/block trace and `.neodbg`-compatible export builder.
pub mod debug_trace;
mod diagnostic;
#[cfg(feature = "jsonrpsee-server")]
mod jsonrpsee_adapter;
/// Read-only Model Context Protocol (MCP) JSON-RPC 2.0 handler.
pub mod mcp;
pub mod middleware;
/// JSON-RPC parameter model types (`Address`, block identifiers, contract identifiers, signers/witnesses).
pub mod model;
/// OpenAPI v3.1 specification and `/llms.txt` discovery descriptors.
pub mod openapi;
mod parameter_converter;
mod routes;
mod rpc_error;
mod rpc_error_factory;
mod rpc_exception;
mod rpc_handler_macros;
pub mod rpc_helpers;
mod rpc_method_attribute;
mod rpc_registry;
mod rpc_relay;
mod rpc_server;
mod rpc_server_application_logs;
mod rpc_server_blockchain;
mod rpc_server_node;
mod rpc_server_oracle;
mod rpc_server_privacy;
mod rpc_server_settings;
mod rpc_server_state;
mod rpc_server_tokens_tracker;
mod rpc_server_utilities;
mod rpc_server_wallet;
mod rpc_tls;
mod rpc_transport;
mod session;
pub mod smart_contract;
#[cfg(test)]
mod test_support;
pub mod tokens_tracker;
/// Enterprise HMAC-SHA256 signed webhook envelopes and replay verification.
pub mod webhook;
pub mod ws;

// Public exports
pub use crate::client::runtime_bridge::{BlockOnError, block_on_send};
pub use rpc_error::RpcError as ServerRpcError;
pub use rpc_exception::RpcException;
pub(crate) use rpc_handler_macros::rpc_handlers;
pub use rpc_method_attribute::RpcMethodDescriptor;
pub use rpc_registry::{SERVERS, get_server, register_server, remove_server};
pub use rpc_server::{RpcCallback, RpcHandler, RpcRawCallback, RpcServer, RpcSignerRuntime};
pub use rpc_server_application_logs::RpcServerApplicationLogs;
pub use rpc_server_blockchain::RpcServerBlockchain;
pub use rpc_server_node::RpcServerNode;
pub use rpc_server_oracle::RpcServerOracle;
pub use rpc_server_privacy::{EncryptedTransactionSubmitter, MempoolCiphertext, RpcServerPrivacy};
pub use rpc_server_settings::{RpcServerConfig, RpcServerSettings};
pub use rpc_server_state::RpcServerState;
pub use rpc_server_tokens_tracker::RpcServerTokensTracker;
pub use rpc_server_utilities::RpcServerUtilities;
pub use rpc_server_wallet::RpcServerWallet;
pub use rpc_tls::build_tls_config_from_settings;
pub use session::Session;

#[cfg(feature = "jsonrpsee-server")]
pub use jsonrpsee_adapter::{
    JsonRpseeAdapterError, JsonRpseeBatchLimits, JsonRpseeContext, build_jsonrpsee_module,
    build_jsonrpsee_module_with_disabled, build_jsonrpsee_module_with_external_auth,
    jsonrpsee_server_config,
};

// Re-export smart contract handlers
pub use smart_contract::RpcServerSmartContract;

// Re-export WebSocket types
pub use ws::{
    SharedWsEventBridge, WsEvent, WsEventBridge, WsEventType, WsNotification, stack_item_to_ws_json,
};
