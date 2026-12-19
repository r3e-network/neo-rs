//! Shared RPC helper functions.
//!
//! This module consolidates common helper functions used across RPC server modules
//! to eliminate code duplication.

use neo_primitives::codec::Serializable;
use neo_primitives::{CallFlags, UInt160, UInt256};
use neo_vm::ScriptBuilder;
use serde_json::Value;
use std::future::Future;
use std::str::FromStr;

use crate::client::runtime_bridge::block_on_send;

use crate::rpc_error::RpcError;
use crate::rpc_exception::RpcException;
use neo_cryptography::Base64;

/// Creates an RpcException for invalid parameters.
#[inline]
pub fn invalid_params(message: impl Into<String>) -> RpcException {
    RpcException::from(RpcError::invalid_params().with_data(message.into()))
}

/// Number of hex characters in a correlation identifier handed back to clients.
const CORRELATION_ID_LEN: usize = 16;

/// Generates a short opaque identifier used to correlate a client-visible
/// error with the corresponding server-side log record.
#[must_use]
pub fn new_correlation_id() -> String {
    let mut id = uuid::Uuid::new_v4().simple().to_string();
    id.truncate(CORRELATION_ID_LEN);
    id
}

/// Creates an RpcException for internal server errors.
///
/// The caller-supplied detail is written to the server log under a freshly
/// generated correlation identifier and is *never* echoed back to the client:
/// internal error text routinely embeds filesystem paths, storage keys and
/// other implementation details that must not cross the RPC boundary. Clients
/// receive a generic message plus the identifier so operators can locate the
/// matching log record.
#[inline]
pub fn internal_error(message: impl ToString) -> RpcException {
    redacted_internal!(
        "neo::rpc",
        RpcError::internal_server_error(),
        "Internal error",
        message
    )
}

/// Logs an internal detail that must not reach the client and answers with
/// `error` carrying `label` plus a correlation identifier instead.
///
/// This is the workspace's one redaction path for internal RPC failures:
/// every domain that reports a narrower code and log target than
/// [`internal_error`] expands the same code, and `tracing` needs a constant
/// target, which is why it is a macro rather than a function.
macro_rules! redacted_internal {
    ($target:literal, $error:expr, $label:literal, $detail:expr) => {{
        let correlation_id = $crate::rpc_helpers::new_correlation_id();
        ::tracing::error!(
            target: $target,
            correlation_id = %correlation_id,
            detail = %$detail.to_string(),
            concat!($label, " detail withheld from client")
        );
        $crate::rpc_exception::RpcException::from(
            $error.with_data(format!(concat!($label, ". Reference: {}"), correlation_id)),
        )
    }};
}
pub(crate) use redacted_internal;

/// Resolves `fut` from synchronous RPC code: inside a multi-thread runtime
/// through `block_in_place`, otherwise on a fresh single-thread runtime. A
/// panicking worker is reported as an internal error; the future's own error
/// keeps the mapping its caller gives it.
pub(crate) fn block_on_rpc<T, E>(
    fut: impl Future<Output = Result<T, E>> + Send,
) -> Result<T, RpcException>
where
    T: Send,
    E: Into<RpcException> + Send,
{
    block_on_send(fut)
        .map_err(|error| internal_error(error.to_string()))?
        .map_err(Into::into)
}

/// Serializes a Neo wire-compatible payload and encodes it with standard Base64.
#[inline]
pub fn serialize_to_base64<T>(value: &T) -> Result<String, RpcException>
where
    T: Serializable,
{
    crate::client::serialization::serializable_to_base64(value).map_err(internal_error)
}

/// Emits the tail of a `System.Contract.Call` invocation: the call flags, the
/// method name, the target contract and the syscall itself.
///
/// The caller places the argument array on the stack first; every RPC path
/// that builds a contract call shares this tail, so the wire shape has one
/// owner. Fails only when the syscall cannot be encoded.
pub fn emit_contract_invocation(
    builder: &mut ScriptBuilder,
    contract: &UInt160,
    method: &str,
    flags: CallFlags,
) -> Result<(), String> {
    builder.emit_push_int(i64::from(flags.bits()));
    builder.emit_push(method.as_bytes());
    let hash_bytes = contract.to_bytes();
    builder.emit_push(&hash_bytes);
    builder
        .emit_syscall("System.Contract.Call")
        .map_err(|err| err.to_string())?;
    Ok(())
}

/// Extracts a string parameter from JSON-RPC params.
#[inline]
pub fn expect_string_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<String, RpcException> {
    params
        .get(index)
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .ok_or_else(|| invalid_params(format!("{method} expects string parameter {}", index + 1)))
}

/// Extracts and decodes a trimmed base64 parameter using the standard RPC byte error.
#[inline]
pub fn expect_base64_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<Vec<u8>, RpcException> {
    let text = params.get(index).and_then(Value::as_str).ok_or_else(|| {
        invalid_params(format!("{method} expects base64 parameter {}", index + 1))
    })?;
    decode_trimmed_base64_text(text, "Invalid Base64-encoded bytes")
}

/// Extracts and decodes a trimmed base64 parameter with a custom decode error.
#[inline]
pub fn expect_base64_param_with_decode_message(
    params: &[Value],
    index: usize,
    method: &str,
    decode_error: impl Into<String>,
) -> Result<Vec<u8>, RpcException> {
    let text = expect_string_param(params, index, method)?;
    decode_trimmed_base64_text(&text, decode_error)
}

/// Extracts and decodes an exact base64 parameter where missing and invalid
/// values share the same RPC error message.
#[inline]
pub fn expect_base64_param_with_message(
    params: &[Value],
    index: usize,
    message: impl Into<String>,
) -> Result<Vec<u8>, RpcException> {
    let message = message.into();
    let text = params
        .get(index)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params(message.clone()))?;
    decode_base64_text(text, message)
}

/// Decodes an exact base64 string with a custom RPC error message.
#[inline]
pub fn decode_base64_text(
    text: &str,
    error_message: impl Into<String>,
) -> Result<Vec<u8>, RpcException> {
    Base64::try_decode(text).map_err(|_| invalid_params(error_message.into()))
}

/// Decodes a trimmed base64 string with a custom RPC error message.
#[inline]
pub fn decode_trimmed_base64_text(
    text: &str,
    error_message: impl Into<String>,
) -> Result<Vec<u8>, RpcException> {
    decode_base64_text(text.trim(), error_message)
}

/// Extracts a u32 parameter from JSON-RPC params.
#[inline]
pub fn expect_u32_param(params: &[Value], index: usize, method: &str) -> Result<u32, RpcException> {
    let value = params.get(index).ok_or_else(|| {
        invalid_params(format!("{method} expects integer parameter {}", index + 1))
    })?;
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| invalid_params(format!("{method} expects integer parameter {}", index + 1)))
}

/// Extracts a u64 parameter from JSON-RPC params.
#[inline]
pub fn expect_u64_param(params: &[Value], index: usize, method: &str) -> Result<u64, RpcException> {
    let value = params.get(index).ok_or_else(|| {
        invalid_params(format!("{method} expects integer parameter {}", index + 1))
    })?;
    value
        .as_u64()
        .ok_or_else(|| invalid_params(format!("{method} expects integer parameter {}", index + 1)))
}

/// Parses a UInt160 from JSON-RPC params.
#[inline]
pub fn parse_uint160(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<UInt160, RpcException> {
    let text = expect_string_param(params, index, method)?;
    UInt160::from_str(&text)
        .map_err(|err| invalid_params(format!("invalid UInt160 '{text}': {err}")))
}

/// Parses a UInt256 from JSON-RPC params.
#[inline]
pub fn parse_uint256(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<UInt256, RpcException> {
    let text = expect_string_param(params, index, method)?;
    UInt256::from_str(&text)
        .map_err(|err| invalid_params(format!("invalid UInt256 '{text}': {err}")))
}

/// Parses a hex-only UInt256 parameter; a value that is not a hash reports
/// the offending text.
#[inline]
pub fn expect_hex_hash_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<UInt256, RpcException> {
    let text = expect_string_param(params, index, method)?;
    UInt256::from_str(&text).map_err(|err| invalid_params(format!("invalid hash '{text}': {err}")))
}

/// Parses a hash (UInt256) parameter, accepting both hex and base64.
#[inline]
pub fn expect_hash_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<UInt256, RpcException> {
    let text = expect_string_param(params, index, method)?;
    // Try hex first, then base64
    UInt256::from_str(&text)
        .or_else(|_| {
            Base64::try_decode(&text)
                .ok()
                .and_then(|bytes| UInt256::from_bytes(&bytes).ok())
                .ok_or(())
        })
        .map_err(|_| {
            invalid_params(format!(
                "{method} expects valid hash at parameter {}",
                index + 1
            ))
        })
}

/// Parses an optional boolean parameter (defaults to false).
#[inline]
pub fn parse_verbose(param: Option<&Value>) -> Result<bool, RpcException> {
    match param {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Number(n)) => Ok(n.as_i64().is_some_and(|v| v != 0)),
        Some(_) => Err(invalid_params("verbose must be a boolean")),
    }
}
