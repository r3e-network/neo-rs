use neo_cryptography::Base64;
use neo_json::{JArray, JObject, JToken};
use neo_primitives::OracleResponseCode;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_wallets::helper::Helper as WalletHelper;
use num_bigint::BigInt;
use serde_json::Value as JsonValue;
use std::{fmt::Display, str::FromStr};

/// Reads a required string field from a JSON object.
pub(crate) fn required_string(json: &JObject, field: &str) -> Result<String, String> {
    json.get(field)
        .and_then(JToken::as_string)
        .ok_or_else(|| format!("Missing or invalid '{field}' field"))
}

/// Reads an optional string field from a JSON object.
pub(crate) fn optional_string(json: &JObject, field: &str) -> Option<String> {
    json.get(field).and_then(JToken::as_string)
}

/// Builds a string token for `Some` values and `Null` for missing values.
pub(crate) fn optional_string_or_null(value: Option<impl Into<String>>) -> JToken {
    value.map_or(JToken::Null, |value| JToken::String(value.into()))
}

/// Inserts a string token for `Some` values and `Null` for missing values.
pub(crate) fn insert_optional_string(
    json: &mut JObject,
    field: &str,
    value: Option<impl Into<String>>,
) {
    json.insert(field.to_string(), optional_string_or_null(value));
}

/// Reads a required numeric field as a `u64`.
pub(crate) fn required_u64_number(json: &JObject, field: &str) -> Result<u64, String> {
    json.get(field)
        .and_then(JToken::as_number)
        .map(|value| value as u64)
        .ok_or_else(|| format!("Missing or invalid '{field}' field"))
}

/// Reads a required numeric field as a `u32`.
pub(crate) fn required_u32_number(json: &JObject, field: &str) -> Result<u32, String> {
    json.get(field)
        .and_then(JToken::as_number)
        .map(|value| value as u32)
        .ok_or_else(|| format!("Missing or invalid '{field}' field"))
}

/// Reads a required numeric field as a `u16`.
pub(crate) fn required_u16_number(json: &JObject, field: &str) -> Result<u16, String> {
    json.get(field)
        .and_then(JToken::as_number)
        .map(|value| value as u16)
        .ok_or_else(|| format!("Missing or invalid '{field}' field"))
}

/// Parses a token that may be encoded as either a JSON number or decimal string.
pub(crate) fn parse_number_or_string_token<T>(
    token: &JToken,
    value_name: &str,
    invalid_type_error: &str,
    from_number: impl FnOnce(f64) -> T,
) -> Result<T, String>
where
    T: FromStr,
{
    if let Some(number) = token.as_number() {
        Ok(from_number(number))
    } else if let Some(text) = token.as_string() {
        text.parse::<T>()
            .map_err(|_| format!("Invalid {value_name} value: {text}"))
    } else {
        Err(invalid_type_error.to_string())
    }
}

/// Reads a required decimal integer string field as a `BigInt`.
pub(crate) fn required_bigint_string(
    json: &JObject,
    field: &str,
    value_name: &str,
) -> Result<BigInt, String> {
    let value = required_string(json, field)?;
    if value.len() > 128 {
        return Err(format!(
            "Invalid {value_name}: exceeds maximum decimal length"
        ));
    }
    BigInt::from_str(&value).map_err(|_| format!("Invalid {value_name}: {value}"))
}

/// Reads a required `UInt256` string field.
pub(crate) fn required_uint256(json: &JObject, field: &str) -> Result<UInt256, String> {
    let value = required_string(json, field)?;
    UInt256::parse(&value).map_err(|_| format!("Missing or invalid '{field}' field"))
}

/// Parses either a hex script hash or an address using the supplied protocol settings.
pub(crate) fn parse_script_hash_or_address(
    value: &str,
    protocol_settings: &ProtocolSettings,
) -> Result<UInt160, String> {
    UInt160::parse_hash_or_address(value, protocol_settings.address_version)
        .ok_or_else(|| "Invalid script hash or address".to_string())
}

/// Reads a required script-hash-or-address field.
pub(crate) fn required_script_hash_or_address(
    json: &JObject,
    field: &str,
    protocol_settings: &ProtocolSettings,
    value_name: &str,
) -> Result<UInt160, String> {
    let value = required_string(json, field)?;
    parse_script_hash_or_address(&value, protocol_settings)
        .map_err(|_| format!("Invalid {value_name}: {value}"))
}

/// Reads an optional script-hash-or-address field, preserving lossy legacy parsing.
pub(crate) fn optional_script_hash_or_address_lossy(
    json: &JObject,
    field: &str,
    protocol_settings: &ProtocolSettings,
) -> Option<UInt160> {
    optional_string(json, field)
        .as_deref()
        .and_then(|value| parse_script_hash_or_address(value, protocol_settings).ok())
}

/// Reads a required parent address field, preserving the RPC model's legacy address parsing.
pub(crate) fn required_address_script_hash(
    json: &JObject,
    field: &str,
    protocol_settings: &ProtocolSettings,
) -> Result<UInt160, String> {
    let address = required_string(json, field)?;
    if address.starts_with("0x") {
        UInt160::parse(&address).map_err(|_| format!("Invalid address: {address}"))
    } else {
        WalletHelper::to_script_hash(&address, protocol_settings.address_version)
            .map_err(|err| format!("Invalid address: {err}"))
    }
}

/// Builds an ordered JSON object array token.
pub(crate) fn object_array<T>(items: &[T], to_object: impl FnMut(&T) -> JObject) -> JToken {
    object_array_from_iter(items.iter().map(to_object))
}

/// Builds an ordered JSON object array token from an object iterator.
pub(crate) fn object_array_from_iter(objects: impl IntoIterator<Item = JObject>) -> JToken {
    JToken::Array(JArray::from(
        objects.into_iter().map(JToken::Object).collect::<Vec<_>>(),
    ))
}

/// Builds an ordered JSON object array token from a fallible object mapper.
pub(super) fn fallible_object_array<T, E>(
    items: &[T],
    to_object: impl FnMut(&T) -> Result<JObject, E>,
) -> Result<JToken, E> {
    let objects = items.iter().map(to_object).collect::<Result<Vec<_>, E>>()?;
    Ok(object_array_from_iter(objects))
}

/// Builds an ordered JSON array token.
pub(crate) fn token_array<T>(items: &[T], to_token: impl FnMut(&T) -> JToken) -> JToken {
    JToken::Array(JArray::from(items.iter().map(to_token).collect::<Vec<_>>()))
}

/// Builds an ordered JSON array token by cloning existing tokens.
pub(crate) fn cloned_token_array(items: &[JToken]) -> JToken {
    token_array(items, Clone::clone)
}

/// Builds an empty JSON array token.
pub(crate) fn empty_array() -> JToken {
    JToken::Array(JArray::new())
}

/// Parses a string array while preserving the RPC client's historical lossy behavior.
pub(crate) fn parse_string_array_lossy(json: &JObject, field: &str) -> Vec<String> {
    json.get(field)
        .and_then(JToken::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_ref())
                .filter_map(JToken::as_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Parses a `UInt256` string array while preserving the RPC client's historical lossy behavior.
pub(crate) fn parse_uint256_array_lossy(json: &JObject, field: &str) -> Vec<UInt256> {
    parse_string_array_lossy(json, field)
        .into_iter()
        .filter_map(|value| UInt256::parse(&value).ok())
        .collect()
}

/// Parses a JSON object array while preserving the RPC client's historical lossy behavior.
pub(crate) fn parse_object_array_lossy<T>(
    json: &JObject,
    field: &str,
    mut parse: impl FnMut(&JObject) -> Result<T, String>,
) -> Vec<T> {
    json.get(field)
        .and_then(JToken::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_ref())
                .filter_map(JToken::as_object)
                .filter_map(|obj| parse(obj).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Parses present entries from an optional JSON array.
///
/// Missing and non-array fields become an empty vector. Internal `None` slots
/// are skipped, while any present token that fails `parse` aborts the result.
pub(crate) fn parse_optional_present_token_array_strict<T>(
    json: &JObject,
    field: &str,
    parse: impl FnMut(&JToken) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    json.get(field).and_then(JToken::as_array).map_or_else(
        || Ok(Vec::new()),
        |entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_ref())
                .map(parse)
                .collect()
        },
    )
}

/// Parses an optional JSON array where every slot must contain a token.
///
/// Missing and non-array fields become an empty vector. Internal `None` slots
/// abort with `entry_error`, and any present token that fails `parse` aborts the
/// result.
pub(crate) fn parse_optional_token_array_strict<T>(
    json: &JObject,
    field: &str,
    entry_error: &str,
    mut parse: impl FnMut(&JToken) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    json.get(field).and_then(JToken::as_array).map_or_else(
        || Ok(Vec::new()),
        |entries| {
            entries
                .iter()
                .map(|entry| {
                    let token = entry.as_ref().ok_or_else(|| entry_error.to_string())?;
                    parse(token)
                })
                .collect()
        },
    )
}

/// Parses an optional string array where every slot must contain a string token.
pub(crate) fn parse_optional_string_array_strict(
    json: &JObject,
    field: &str,
    entry_error: &str,
) -> Result<Vec<String>, String> {
    json.get(field).and_then(JToken::as_array).map_or_else(
        || Ok(Vec::new()),
        |entries| {
            entries
                .iter()
                .map(|entry| {
                    entry
                        .as_ref()
                        .and_then(JToken::as_string)
                        .ok_or_else(|| entry_error.to_string())
                })
                .collect()
        },
    )
}

/// Parses a base64-encoded string token.
pub(crate) fn parse_base64_token(token: &JToken, field: &str) -> Result<Vec<u8>, String> {
    let text = token
        .as_string()
        .ok_or_else(|| format!("Field '{field}' must be a base64 string"))?;
    Base64::try_decode(text).map_err(|err| format!("Invalid base64 data in '{field}': {err}"))
}

/// Builds a base64 string token.
pub(crate) fn base64_string_token(data: impl AsRef<[u8]>) -> JToken {
    JToken::String(Base64::encode(data.as_ref()))
}

/// Reads a base64 field while preserving lossy RPC model parsing.
pub(crate) fn optional_base64_field_lossy(json: &JObject, field: &str) -> Option<Vec<u8>> {
    json.get(field)
        .and_then(JToken::as_string)
        .and_then(|text| Base64::try_decode(text).ok())
}

/// Parses a u32 token that may be encoded as number or string.
pub(crate) fn parse_u32_token(token: &JToken, field: &str) -> Result<u32, String> {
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
pub(crate) fn parse_u64_token(token: &JToken, field: &str) -> Result<u64, String> {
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
pub(crate) fn parse_i64_token(token: &JToken, field: &str) -> Result<i64, String> {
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
    token: &JToken,
    field: &str,
    integer_kind: &str,
    from_number: impl FnOnce(f64) -> Result<T, String>,
) -> Result<T, String>
where
    T: FromStr,
    T::Err: Display,
{
    match token {
        JToken::Number(number) => from_number(*number),
        JToken::String(text) => text
            .parse::<T>()
            .map_err(|err| format!("Invalid {integer_kind} integer for '{field}': {err}")),
        _ => Err(format!("Field '{field}' must be a number")),
    }
}

/// Parses a nonce token that may be a hex string or number.
pub(crate) fn parse_nonce_token(token: &JToken) -> Result<u64, String> {
    if let Some(text) = token.as_string() {
        let value = text
            .strip_prefix("0x")
            .or_else(|| text.strip_prefix("0X"))
            .unwrap_or(&text);
        u64::from_str_radix(value, 16)
            .map_err(|err| format!("Invalid nonce hex string '{text}': {err}"))
    } else if let Some(number) = token.as_number() {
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
    token: &JToken,
) -> Result<neo_primitives::OracleResponseCode, String> {
    if let Some(text) = token.as_string() {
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
    } else if let Some(number) = token.as_number() {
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

/// Converts an oracle response code to its RPC string representation.
pub(super) const fn oracle_response_code_to_str(code: OracleResponseCode) -> &'static str {
    match code {
        OracleResponseCode::Success => "Success",
        OracleResponseCode::ProtocolNotSupported => "ProtocolNotSupported",
        OracleResponseCode::ConsensusUnreachable => "ConsensusUnreachable",
        OracleResponseCode::NotFound => "NotFound",
        OracleResponseCode::Timeout => "Timeout",
        OracleResponseCode::Forbidden => "Forbidden",
        OracleResponseCode::ResponseTooLarge => "ResponseTooLarge",
        OracleResponseCode::InsufficientFunds => "InsufficientFunds",
        OracleResponseCode::ContentTypeNotSupported => "ContentTypeNotSupported",
        OracleResponseCode::Error => "Error",
    }
}

pub(crate) fn jtoken_to_serde(token: &JToken) -> Result<JsonValue, String> {
    serde_json::from_str(&token.to_string()).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests;
