//! RPC error types

/// Client-side JSON-RPC error.
///
/// Alias of [`crate::rpc_error::RpcError`]: the JSON-RPC error payload has a
/// single canonical definition inside `neo-rpc-server`.
pub type ClientRpcError = crate::rpc_error::RpcError;
