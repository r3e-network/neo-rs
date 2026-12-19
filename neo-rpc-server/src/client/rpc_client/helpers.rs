// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_client/helpers.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::ClientRpcError;
use super::super::models::RpcPlugin;
use neo_primitives::UInt256;
use serde_json::{Map, Value};

pub(super) fn token_as_string(token: Value, context: &str) -> Result<String, ClientRpcError> {
    match token {
        Value::String(value) => Ok(value),
        Value::Number(value) => Ok(value.to_string()),
        Value::Bool(value) => Ok(value.to_string()),
        _ => Err(ClientRpcError::with_code(
            -32603,
            format!("{context}: expected string token"),
        )),
    }
}

pub(super) fn token_as_number(token: Value, context: &str) -> Result<f64, ClientRpcError> {
    match token {
        Value::Number(value) => value.as_f64().ok_or_else(|| {
            ClientRpcError::with_code(-32603, format!("{context}: expected numeric token"))
        }),
        Value::String(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Ok(0.0);
            }
            Ok(trimmed.parse::<f64>().unwrap_or(f64::NAN))
        }
        Value::Bool(value) => Ok(if value { 1.0 } else { 0.0 }),
        _ => Err(ClientRpcError::with_code(
            -32603,
            format!("{context}: expected numeric token"),
        )),
    }
}

pub(super) fn token_as_object(
    token: Value,
    context: &str,
) -> Result<Map<String, Value>, ClientRpcError> {
    match token {
        Value::Object(obj) => Ok(obj),
        _ => Err(ClientRpcError::with_code(
            -32603,
            format!("{context}: expected object token"),
        )),
    }
}

pub(super) fn parse_object_field<T>(
    token: Value,
    context: &str,
    field: &str,
    missing_error: &str,
    parse_field: impl FnOnce(&Value) -> Result<T, ClientRpcError>,
) -> Result<T, ClientRpcError> {
    let obj = token_as_object(token, context)?;
    let field_token = obj
        .get(field)
        .ok_or_else(|| ClientRpcError::with_code(-32603, missing_error))?;
    parse_field(field_token)
}

#[cfg(test)]
pub(super) fn token_as_boolean(token: Value, context: &str) -> Result<bool, ClientRpcError> {
    match token {
        Value::Bool(value) => Ok(value),
        Value::Number(value) => Ok(value.as_f64().is_some_and(|v| v != 0.0)),
        Value::String(value) => Ok(!value.is_empty()),
        Value::Array(_) | Value::Object(_) => Ok(true),
        _ => Err(ClientRpcError::with_code(
            -32603,
            format!("{context}: expected boolean token"),
        )),
    }
}

pub(super) fn parse_i64_number_or_string_token(
    token: &Value,
    value_name: &str,
    invalid_type_error: &str,
) -> Result<i64, ClientRpcError> {
    match token {
        Value::Number(value) => value
            .as_i64()
            .or_else(|| value.as_f64().map(|v| v as i64))
            .ok_or_else(|| ClientRpcError::with_code(-32603, invalid_type_error)),
        Value::String(value) => value.parse::<i64>().map_err(|_| {
            ClientRpcError::with_code(-32603, format!("Invalid {value_name} value: {value}"))
        }),
        _ => Err(ClientRpcError::with_code(-32603, invalid_type_error)),
    }
}

pub(super) fn parse_i64_object_field(
    token: Value,
    context: &str,
    field: &str,
    missing_error: &str,
    value_name: &str,
    invalid_type_error: &str,
) -> Result<i64, ClientRpcError> {
    parse_object_field(token, context, field, missing_error, |field_token| {
        parse_i64_number_or_string_token(field_token, value_name, invalid_type_error)
    })
}

pub(super) fn parse_uint256_string_token(
    token: &Value,
    missing_or_type_error: &str,
    invalid_hash_prefix: &str,
) -> Result<UInt256, ClientRpcError> {
    let hash = token
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ClientRpcError::with_code(-32603, missing_or_type_error))?;
    UInt256::parse(&hash)
        .map_err(|err| ClientRpcError::with_code(-32603, format!("{invalid_hash_prefix}: {err}")))
}

pub(super) fn parse_uint256_object_field(
    token: Value,
    context: &str,
    field: &str,
    missing_or_type_error: &str,
    invalid_hash_prefix: &str,
) -> Result<UInt256, ClientRpcError> {
    parse_object_field(
        token,
        context,
        field,
        missing_or_type_error,
        |field_token| {
            parse_uint256_string_token(field_token, missing_or_type_error, invalid_hash_prefix)
        },
    )
}

pub(super) fn parse_object_array_result<T, E>(
    result: &Value,
    non_array_error: &str,
    null_entry_error: &str,
    non_object_error: &str,
    mut parse_object: impl FnMut(&Map<String, Value>) -> Result<T, E>,
) -> Result<Vec<T>, ClientRpcError>
where
    E: std::fmt::Display,
{
    let array = result
        .as_array()
        .ok_or_else(|| ClientRpcError::with_code(-32603, non_array_error))?;

    array
        .iter()
        .map(|token| {
            if token.is_null() {
                return Err(ClientRpcError::with_code(-32603, null_entry_error));
            }
            let obj = token
                .as_object()
                .ok_or_else(|| ClientRpcError::with_code(-32603, non_object_error))?;
            parse_object(obj).map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
        })
        .collect()
}

pub(super) fn parse_plugins(result: &Value) -> Result<Vec<RpcPlugin>, ClientRpcError> {
    parse_object_array_result(
        result,
        "listplugins returned non-array",
        "plugin entry was null",
        "plugin entry was not an object",
        |obj| RpcPlugin::from_json(obj).map_err(|err| format!("invalid plugin entry: {err}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_as_string_accepts_number_and_boolean() {
        let value = token_as_string(neo_primitives::codec::json::number_value(12.0), "ctx")
            .expect("number");
        assert_eq!(value, "12");
        let value = token_as_string(Value::Bool(true), "ctx").expect("bool");
        assert_eq!(value, "true");
    }

    #[test]
    fn token_as_number_accepts_string_and_boolean() {
        let value = token_as_number(Value::String("7".into()), "ctx").expect("string");
        assert_eq!(value, 7.0);
        let value = token_as_number(Value::Bool(false), "ctx").expect("bool");
        assert_eq!(value, 0.0);
        let value = token_as_number(Value::String(String::new()), "ctx").expect("empty");
        assert_eq!(value, 0.0);
        let value = token_as_number(Value::String("nope".into()), "ctx").expect("nan");
        assert!(value.is_nan());
    }

    #[test]
    fn token_as_boolean_accepts_string_number_and_container() {
        assert!(token_as_boolean(Value::String("x".into()), "ctx").unwrap());
        assert!(!token_as_boolean(Value::String(String::new()), "ctx").unwrap());
        assert!(token_as_boolean(neo_primitives::codec::json::number_value(1.0), "ctx").unwrap());
        assert!(!token_as_boolean(neo_primitives::codec::json::number_value(0.0), "ctx").unwrap());
        assert!(token_as_boolean(Value::Array(Vec::new()), "ctx").unwrap());
        assert!(token_as_boolean(Value::Object(Map::new()), "ctx").unwrap());
    }

    #[test]
    fn object_field_helpers_preserve_field_errors() {
        let err = parse_object_field(Value::Null, "ctx", "field", "missing field", |_| Ok(()))
            .expect_err("non-object should fail");
        assert_eq!(err.message(), "ctx: expected object token");

        let err = parse_object_field(
            Value::Object(Map::new()),
            "ctx",
            "field",
            "missing field",
            |_| Ok::<(), ClientRpcError>(()),
        )
        .expect_err("missing field should fail");
        assert_eq!(err.message(), "missing field");
    }

    #[test]
    fn scalar_field_parsers_preserve_rpc_errors() {
        let fee = parse_i64_number_or_string_token(
            &Value::String("42".into()),
            "networkfee",
            "Invalid networkfee token type",
        )
        .expect("string fee");
        assert_eq!(fee, 42);

        let err = parse_i64_number_or_string_token(
            &Value::Bool(true),
            "networkfee",
            "Invalid networkfee token type",
        )
        .expect_err("boolean fee should fail");
        assert_eq!(err.message(), "Invalid networkfee token type");

        let hash = UInt256::zero().to_string();
        let parsed = parse_uint256_string_token(
            &Value::String(hash),
            "Missing hash in submitblock",
            "Invalid block hash",
        )
        .expect("hash");
        assert_eq!(parsed, UInt256::zero());

        let err = parse_uint256_string_token(
            &neo_primitives::codec::json::number_value(1.0),
            "Missing hash in submitblock",
            "Invalid block hash",
        )
        .expect_err("non-string hash should fail");
        assert_eq!(err.message(), "Missing hash in submitblock");
    }

    #[test]
    fn object_array_result_preserves_supplied_error_messages() {
        let err = parse_object_array_result(
            &Value::Null,
            "not array",
            "null entry",
            "not object",
            |_| Ok::<(), ClientRpcError>(()),
        )
        .expect_err("non-array should fail");
        assert_eq!(err.message(), "not array");

        let err = parse_object_array_result(
            &Value::Array(vec![Value::Null]),
            "not array",
            "null entry",
            "not object",
            |_| Ok::<(), ClientRpcError>(()),
        )
        .expect_err("null entry should fail");
        assert_eq!(err.message(), "null entry");

        let err = parse_object_array_result(
            &Value::Array(vec![Value::String("x".into())]),
            "not array",
            "null entry",
            "not object",
            |_| Ok::<(), ClientRpcError>(()),
        )
        .expect_err("non-object entry should fail");
        assert_eq!(err.message(), "not object");
    }
}
