use neo_cryptography::Base64;
use neo_primitives::OracleResponseCode;
use serde_json::Value as JsonValue;
use std::{fmt::Display, str::FromStr};

/// Parses an optional JSON array where every slot must contain a token.
pub(crate) fn parse_optional_token_array_strict<T>(
    json: &serde_json::Map<String, JsonValue>,
    field: &str,
    entry_error: &str,
    mut parse: impl FnMut(&JsonValue) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    json.get(field).and_then(JsonValue::as_array).map_or_else(
        || Ok(Vec::new()),
        |entries| {
            entries
                .iter()
                .map(|token| {
                    if token.is_null() {
                        return Err(entry_error.to_string());
                    }
                    parse(token)
                })
                .collect()
        },
    )
}

/// Parses a base64-encoded string token.
pub(crate) fn parse_base64_token(token: &JsonValue, field: &str) -> Result<Vec<u8>, String> {
    let text = token
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("Field '{field}' must be a base64 string"))?;
    Base64::try_decode(text).map_err(|err| format!("Invalid base64 data in '{field}': {err}"))
}

/// Parses a u32 token that may be encoded as number or string.
pub(crate) fn parse_u32_token(token: &JsonValue, field: &str) -> Result<u32, String> {
    parse_integer_token(token, field, "unsigned", |number| {
        if !number.is_finite()
            || number.fract() != 0.0
            || !(0.0..=f64::from(u32::MAX)).contains(&number)
        {
            return Err(format!("Invalid unsigned integer for '{field}': {number}"));
        }
        Ok(number as u32)
    })
}

/// Parses a u64 token that may be encoded as number or string.
pub(crate) fn parse_u64_token(token: &JsonValue, field: &str) -> Result<u64, String> {
    parse_integer_token(token, field, "unsigned", |number| {
        if !number.is_finite()
            || number.fract() != 0.0
            || number < 0.0
            || number >= 18_446_744_073_709_551_616.0
        {
            return Err(format!("Invalid unsigned integer for '{field}': {number}"));
        }
        Ok(number as u64)
    })
}

/// Parses an i64 token that may be encoded as number or string.
pub(crate) fn parse_i64_token(token: &JsonValue, field: &str) -> Result<i64, String> {
    parse_integer_token(token, field, "signed", |number| {
        if !number.is_finite()
            || number.fract() != 0.0
            || number < -9_223_372_036_854_775_808.0
            || number >= 9_223_372_036_854_775_808.0
        {
            return Err(format!("Invalid signed integer for '{field}': {number}"));
        }
        Ok(number as i64)
    })
}

fn parse_integer_token<T>(
    token: &JsonValue,
    field: &str,
    integer_kind: &str,
    from_number: impl FnOnce(f64) -> Result<T, String>,
) -> Result<T, String>
where
    T: FromStr,
    T::Err: Display,
{
    match token {
        JsonValue::Number(number) => from_number(
            number
                .as_f64()
                .ok_or_else(|| format!("Invalid {integer_kind} integer for '{field}': {number}"))?,
        ),
        JsonValue::String(text) => text
            .parse::<T>()
            .map_err(|err| format!("Invalid {integer_kind} integer for '{field}': {err}")),
        _ => Err(format!("Field '{field}' must be a number")),
    }
}

/// Parses a nonce token that may be a hex string or number.
pub(crate) fn parse_nonce_token(token: &JsonValue) -> Result<u64, String> {
    if let Some(text) = token.as_str().map(str::to_owned) {
        let value = text
            .strip_prefix("0x")
            .or_else(|| text.strip_prefix("0X"))
            .unwrap_or(&text);
        u64::from_str_radix(value, 16)
            .map_err(|err| format!("Invalid nonce hex string '{text}': {err}"))
    } else if let Some(number) = token.as_f64() {
        if !number.is_finite()
            || number.fract() != 0.0
            || number < 0.0
            || number >= 18_446_744_073_709_551_616.0
        {
            return Err(format!("Invalid nonce numeric value: {number}"));
        }
        Ok(number as u64)
    } else {
        Err("Nonce value must be a hex string or number".to_string())
    }
}

/// Parses an oracle response code supporting string, hex, or numeric values.
pub(crate) fn parse_oracle_response_code(
    token: &JsonValue,
) -> Result<OracleResponseCode, String> {
    if let Some(text) = token.as_str().map(str::to_owned) {
        match text.as_str() {
            "Success" => Ok(OracleResponseCode::Success),
            "ProtocolNotSupported" => Ok(OracleResponseCode::ProtocolNotSupported),
            "ConsensusUnreachable" => Ok(OracleResponseCode::ConsensusUnreachable),
            "NotFound" => Ok(OracleResponseCode::NotFound),
            "Timeout" => Ok(OracleResponseCode::Timeout),
            "Forbidden" => Ok(OracleResponseCode::Forbidden),
            "ResponseTooLarge" => Ok(OracleResponseCode::ResponseTooLarge),
            "InsufficientFunds" => Ok(OracleResponseCode::InsufficientFunds),
            "ContentTypeNotSupported" => Ok(OracleResponseCode::ContentTypeNotSupported),
            "Error" => Ok(OracleResponseCode::Error),
            other => {
                let value = if let Some(hex) = other
                    .strip_prefix("0x")
                    .or_else(|| other.strip_prefix("0X"))
                {
                    u8::from_str_radix(hex, 16)
                } else {
                    other.parse::<u8>()
                }
                .map_err(|err| format!("Invalid oracle response code '{other}': {err}"))?;
                OracleResponseCode::from_byte(value).ok_or_else(|| {
                    format!("Unknown oracle response code value '{other}' in RPC payload")
                })
            }
        }
    } else if let Some(number) = token.as_f64() {
        if !number.is_finite() || number.fract() != 0.0 || !(0.0..=255.0).contains(&number) {
            return Err(format!(
                "Invalid oracle response code numeric value '{number}' in RPC payload"
            ));
        }
        let value = number as u8;
        OracleResponseCode::from_byte(value)
            .ok_or_else(|| format!("Unknown oracle response code value '{value}' in RPC payload"))
    } else {
        Err("OracleResponse attribute 'code' must be a string or number".to_string())
    }
}

pub(crate) fn jtoken_to_serde(token: &JsonValue) -> Result<JsonValue, String> {
    serde_json::from_str(&token.to_string()).map_err(|err| err.to_string())
}
