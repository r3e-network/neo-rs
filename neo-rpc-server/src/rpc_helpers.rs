//! Shared RPC helper functions.
//!
//! This module consolidates common helper functions used across RPC server modules
//! to eliminate code duplication.

use neo_primitives::codec::Serializable;
use neo_primitives::{CallFlags, UInt160, UInt256};
use neo_vm::ScriptBuilder;
use serde_json::Value;
use std::borrow::Cow;
use std::future::Future;
use std::str::FromStr;

use crate::runtime_bridge::block_on_send;

use crate::rpc_error::RpcError;
use neo_cryptography::Base64;

/// Resolve the exact height using the same pinned chain view as the caller.
/// The validation cursor can advance past unsigned or missing heights.
pub(crate) fn state_root_at_height(
    store: &neo_storage::persistence::StoreCache,
    height: u32,
) -> Result<Option<neo_system::state_service::StateRoot>, RpcError> {
    use neo_system::state_service::commit_handlers::{
        read_state_root_record, read_validated_state_root_record,
    };
    match read_validated_state_root_record(store, height).map_err(internal_error)? {
        Some(root) => Ok(Some(root)),
        None => read_state_root_record(store, height).map_err(internal_error),
    }
}

/// Registration uses ASCII folding. Borrow the common lowercase spelling and
/// leave the original method available for errors and diagnostics.
#[inline]
pub(crate) fn rpc_method_key(method: &str) -> Cow<'_, str> {
    // A non-short-circuiting reduction also vectorizes for long unknown names.
    let has_uppercase = method
        .bytes()
        .fold(false, |seen, b| seen | b.is_ascii_uppercase());
    if has_uppercase {
        Cow::Owned(method.to_ascii_lowercase())
    } else {
        Cow::Borrowed(method)
    }
}

/// Creates an RpcError for invalid parameters.
#[inline]
pub fn invalid_params(message: impl Into<String>) -> RpcError {
    RpcError::invalid_params().with_data(message.into())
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

/// Creates an RpcError for internal server errors.
///
/// The caller-supplied detail is written to the server log under a freshly
/// generated correlation identifier and is *never* echoed back to the client:
/// internal error text routinely embeds filesystem paths, storage keys and
/// other implementation details that must not cross the RPC boundary. Clients
/// receive a generic message plus the identifier so operators can locate the
/// matching log record.
#[inline]
pub fn internal_error(message: impl ToString) -> RpcError {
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
        $error.with_data(format!(concat!($label, ". Reference: {}"), correlation_id))
    }};
}
pub(crate) use redacted_internal;

/// Resolves `fut` from synchronous RPC code: inside a multi-thread runtime
/// through `block_in_place`, otherwise on a fresh single-thread runtime. A
/// panicking worker is reported as an internal error; the future's own error
/// keeps the mapping its caller gives it.
pub(crate) fn block_on_rpc<T, E>(
    fut: impl Future<Output = Result<T, E>> + Send,
) -> Result<T, RpcError>
where
    T: Send,
    E: Into<RpcError> + Send,
{
    block_on_send(fut)
        .map_err(|error| internal_error(error.to_string()))?
        .map_err(Into::into)
}

/// Serializes a Neo wire-compatible payload and encodes it with standard Base64.
#[inline]
pub fn serialize_to_base64<T>(value: &T) -> Result<String, RpcError>
where
    T: Serializable,
{
    crate::serialization::serializable_to_base64(value).map_err(internal_error)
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
) -> Result<(), RpcError> {
    builder.emit_push_int(i64::from(flags.bits()));
    builder.emit_push(method.as_bytes());
    let hash_bytes = contract.to_bytes();
    builder.emit_push(&hash_bytes);
    builder
        .emit_syscall("System.Contract.Call")
        .map_err(|err| internal_error(err.to_string()))?;
    Ok(())
}

/// Extracts a string parameter from JSON-RPC params.
#[inline]
pub fn expect_string_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<String, RpcError> {
    params
        .get(index)
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .ok_or_else(|| invalid_params(format!("{method} expects string parameter {}", index + 1)))
}

pub(crate) fn required_read_param<'a>(
    params: &'a [Value],
    index: usize,
    name: &str,
) -> Result<&'a Value, RpcError> {
    params
        .get(index)
        .filter(|value| !value.is_null())
        .ok_or_else(|| invalid_params(format!("Required parameter '{name}' is missing")))
}

/// .NET accepts ASCII whitespace around a number, followed by any trailing NULs.
pub(crate) fn trim_number_text(text: &str) -> &str {
    text.trim_end_matches('\0')
        .trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
}

/// ParameterConverter converts numbers through a double, checking range before
/// the integral test. .NET double.Epsilon is the smallest positive subnormal.
pub(crate) fn read_integer(value: &Value, range: std::ops::RangeInclusive<f64>) -> Option<f64> {
    let number = match value {
        Value::String(text) if !text.is_empty() => trim_number_text(text).parse::<f64>().ok(),
        _ => neo_primitives::codec::json::as_csharp_number(value),
    };
    number.filter(|n| range.contains(n) && n.fract().abs() <= f64::from_bits(1))
}

/// Bind a required UInt32 using the C# RPC ParameterConverter's numeric rules.
pub(crate) fn required_read_u32(
    params: &[Value],
    index: usize,
    name: &str,
) -> Result<u32, RpcError> {
    let value = required_read_param(params, index, name)?;
    read_integer(value, 0.0..=f64::from(u32::MAX))
        .map(|n| n as u32)
        .ok_or_else(|| invalid_read_value("Invalid System.UInt32 value", value))
}

/// A typed UInt256 parameter, as used by the read-only RPC methods.
pub(crate) fn required_read_hash(
    params: &[Value],
    index: usize,
    name: &str,
) -> Result<UInt256, RpcError> {
    let value = required_read_param(params, index, name)?;
    value
        .as_str()
        .and_then(|text| UInt256::parse(text).ok())
        .ok_or_else(|| invalid_read_value("Invalid UInt256", value))
}

/// A typed UInt160 parameter matching C# `ParameterConverter.ToUInt160`.
pub(crate) fn required_read_uint160(
    params: &[Value],
    index: usize,
    name: &str,
) -> Result<UInt160, RpcError> {
    let value = required_read_param(params, index, name)?;
    value
        .as_str()
        .and_then(|text| UInt160::parse(text).ok())
        .ok_or_else(|| invalid_read_value("Invalid UInt160", value))
}

/// Parses a Neo Base58Check address or hex `UInt160` without attempting Base58
/// decoding on arbitrarily long malformed script-hash inputs.
pub(crate) fn address_hash(text: &str, version: u8) -> Result<UInt160, &'static str> {
    if text.len() < 2 * UInt160::LENGTH {
        UInt160::from_address_with_version(text, version).map_err(|_| "Invalid address")
    } else {
        UInt160::parse(text).map_err(|_| "Invalid script hash")
    }
}

/// A typed Address parameter matching C# `ParameterConverter.ToAddress`.
pub(crate) fn required_read_address(
    params: &[Value],
    index: usize,
    name: &str,
    version: u8,
) -> Result<UInt160, RpcError> {
    let value = required_read_param(params, index, name)?;
    let text = value
        .as_str()
        .ok_or_else(|| invalid_read_value("Invalid Address", value))?;
    address_hash(text, version).map_err(|_| invalid_read_text("Invalid Address", text))
}

// This limits error details only, never the length of a valid parameter.
const MAX_ERROR_INPUT: usize = 128;

pub(crate) fn preview_text(text: &str) -> Cow<'_, str> {
    if text.len() <= MAX_ERROR_INPUT {
        Cow::Borrowed(text)
    } else {
        let end = text.floor_char_boundary(MAX_ERROR_INPUT);
        Cow::Owned(format!("{}...", &text[..end]))
    }
}

pub(crate) fn preview_value(value: &Value) -> String {
    match value {
        Value::String(s) => preview_text(s).into_owned(),
        other => {
            let rendered = other.to_string();
            preview_text(&rendered).into_owned()
        }
    }
}

pub(crate) fn invalid_read_text(label: &str, text: &str) -> RpcError {
    if text.len() > MAX_ERROR_INPUT {
        return invalid_params(label);
    }
    invalid_params(format!("{label}: {text}"))
}

// The C# writer schedules a container's children before emitting them. Reject
// shapes that cannot fit before it allocates that work list. Count delimiters,
// keys and a minimum of one byte per scalar. Each nested call consumes budget.
fn remaining_error_budget(budget: usize, value: &Value) -> Option<usize> {
    match value {
        Value::Array(items) => items
            .iter()
            .try_fold(budget.checked_sub(items.len() + 1)?, remaining_error_budget),
        Value::Object(fields) => fields.iter().try_fold(
            budget.checked_sub(fields.len() + 1)?,
            |left, (key, item)| remaining_error_budget(left.checked_sub(key.len() + 3)?, item),
        ),
        Value::String(text) => budget.checked_sub(text.len() + 2),
        _ => budget.checked_sub(1),
    }
}

fn container_detail<'a>(value: &Value, buffer: &'a mut [u8]) -> Option<&'a str> {
    let capacity = buffer.len();
    remaining_error_budget(capacity, value)?;
    let mut output = &mut buffer[..];
    neo_primitives::codec::json::write_csharp_json_value(value, &mut output, false).ok()?;
    let written = capacity - output.len();
    std::str::from_utf8(&buffer[..written]).ok()
}

pub(crate) fn invalid_read_value(label: &str, value: &Value) -> RpcError {
    // Keep the existing raw input limit for strings. Structured details must
    // fit as complete JSON after C# escaping, with no partial value on failure.
    if matches!(value, Value::Array(_) | Value::Object(_)) {
        let mut buffer = [0; MAX_ERROR_INPUT];
        return container_detail(value, &mut buffer).map_or_else(
            || invalid_params(label),
            |text| invalid_read_text(label, text),
        );
    }
    if !matches!(value, Value::String(s) if s.len() > MAX_ERROR_INPUT)
        && let Ok(detail) = neo_primitives::codec::json::to_csharp_json_string(value, false)
    {
        return invalid_params(format!("{label}: {detail}"));
    }
    invalid_params(label)
}

/// Read-only RPCs use Convert.FromBase64String; canonical input needs no normalization.
pub(crate) fn decode_read_base64(text: &str) -> Option<Vec<u8>> {
    use base64::DecodeError::{InvalidByte, InvalidLastSymbol};
    match Base64::try_decode(text) {
        Ok(bytes) => Some(bytes),
        // Whitespace next to padding can make the strict decoder flag '=' first.
        Err(InvalidByte(_, b' ' | b'\t' | b'\r' | b'\n' | b'=') | InvalidLastSymbol(..)) => {
            Base64::decode_dotnet_semantics(text).ok()
        }
        Err(_) => None,
    }
}

/// ParameterConverter requires a JSON string for byte[] (unlike string storage keys).
pub(crate) fn decode_read_bytes(value: &Value) -> Result<Vec<u8>, RpcError> {
    let text = value
        .as_str()
        .ok_or_else(|| invalid_read_value("Invalid base64-encoded bytes", value))?;
    decode_read_base64(text)
        .ok_or_else(|| invalid_read_value("Invalid Base64-encoded bytes", value))
}

/// Extracts and decodes a trimmed base64 parameter using the standard RPC byte error.
#[inline]
pub fn expect_base64_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<Vec<u8>, RpcError> {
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
) -> Result<Vec<u8>, RpcError> {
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
) -> Result<Vec<u8>, RpcError> {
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
) -> Result<Vec<u8>, RpcError> {
    Base64::try_decode(text).map_err(|_| invalid_params(error_message.into()))
}

/// Decodes a trimmed base64 string with a custom RPC error message.
#[inline]
pub fn decode_trimmed_base64_text(
    text: &str,
    error_message: impl Into<String>,
) -> Result<Vec<u8>, RpcError> {
    decode_base64_text(text.trim(), error_message)
}

/// Extracts a u32 parameter from JSON-RPC params.
#[inline]
pub fn expect_u32_param(params: &[Value], index: usize, method: &str) -> Result<u32, RpcError> {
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
pub fn expect_u64_param(params: &[Value], index: usize, method: &str) -> Result<u64, RpcError> {
    let value = params.get(index).ok_or_else(|| {
        invalid_params(format!("{method} expects integer parameter {}", index + 1))
    })?;
    value
        .as_u64()
        .ok_or_else(|| invalid_params(format!("{method} expects integer parameter {}", index + 1)))
}

/// Parses a UInt160 from JSON-RPC params.
#[inline]
pub fn parse_uint160(params: &[Value], index: usize, method: &str) -> Result<UInt160, RpcError> {
    let text = expect_string_param(params, index, method)?;
    UInt160::from_str(&text)
        .map_err(|err| invalid_params(format!("invalid UInt160 '{}': {err}", preview_text(&text))))
}

/// Parses a UInt256 from JSON-RPC params.
#[inline]
pub fn parse_uint256(params: &[Value], index: usize, method: &str) -> Result<UInt256, RpcError> {
    let text = expect_string_param(params, index, method)?;
    UInt256::from_str(&text)
        .map_err(|err| invalid_params(format!("invalid UInt256 '{}': {err}", preview_text(&text))))
}

/// Parses a hex-only UInt256 parameter; a value that is not a hash reports
/// the offending text.
#[inline]
pub fn expect_hex_hash_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<UInt256, RpcError> {
    let text = expect_string_param(params, index, method)?;
    UInt256::from_str(&text)
        .map_err(|err| invalid_params(format!("invalid hash '{}': {err}", preview_text(&text))))
}

/// Parses a hash (UInt256) parameter, accepting both hex and base64.
#[inline]
pub fn expect_hash_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<UInt256, RpcError> {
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
pub fn parse_verbose(param: Option<&Value>) -> Result<bool, RpcError> {
    match param {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Number(n)) => Ok(n.as_i64().is_some_and(|v| v != 0)),
        Some(_) => Err(invalid_params("verbose must be a boolean")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, json};

    #[test]
    fn read_error_details_apply_the_limit_after_container_escaping() {
        let mut buffer = [0; MAX_ERROR_INPUT];
        for size in [127, 128, 129] {
            // The string alone uses its original UTF-8 length.
            let raw = json!("+".repeat(size));
            let err = invalid_read_value("bad", &raw);
            assert_eq!(err.data() == Some("bad"), size == 129);

            // Quotes and brackets cost four bytes, U+0001 another six.
            let text = "a".repeat(size - 10);
            let value = json!([format!("{text}\x01")]);
            let expected = format!(r#"["{text}\u0001"]"#);
            assert_eq!(expected.len(), size);
            assert_eq!(
                container_detail(&value, &mut buffer),
                (size <= MAX_ERROR_INPUT).then_some(expected.as_str())
            );
        }

        // C# omits the fractional part, preserving the sign of negative zero.
        // A serde_json length preflight would reject both 127-byte arrays.
        for (number, text, count) in [(json!(1.0), "1", 63), (json!(-0.0), "-0", 42)] {
            let values = Value::Array(vec![number; count]);
            let expected = format!("[{}]", vec![text; count].join(","));
            assert_eq!(expected.len(), 127);
            assert_eq!(
                container_detail(&values, &mut buffer),
                Some(expected.as_str())
            );
        }
    }

    #[test]
    fn large_read_errors_skip_unbounded_children() {
        let deep = (0..64).fold(json!(0), |v, _| Value::Array(vec![v]));
        for value in [
            deep,
            Value::Array(vec![Value::Null; 16_384]),
            Value::Object(Map::from_iter([("k".repeat(65_536), json!(0))])),
            json!([{"nested": "x".repeat(65_536)}]),
        ] {
            assert!(remaining_error_budget(MAX_ERROR_INPUT, &value).is_none());
            assert_eq!(invalid_read_value("bad", &value).data(), Some("bad"));
        }
        assert_eq!(
            invalid_read_value("bad", &json!([1])).data(),
            Some("bad: [1]")
        );
    }

    #[test]
    fn preview_truncates_utf8_safely() {
        assert_eq!(preview_text("short"), "short");
        let long = "é".repeat(100);
        let p = preview_text(&long);
        assert!(p.ends_with("..."));
        assert!(p.len() <= MAX_ERROR_INPUT + 3);
        let v = preview_value(&json!(long));
        assert!(v.ends_with("..."));
    }
}
