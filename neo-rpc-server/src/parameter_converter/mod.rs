use neo_execution::contract_parameter::ContractParameter;
use neo_primitives::UInt160;
use serde_json::{Map, Value};
use std::str::FromStr;
use uuid::Uuid;

use super::model::{Address, BlockHashOrIndex, ContractNameOrHashOrId, SignersAndWitnesses};
use super::rpc_error::RpcError;
use super::rpc_helpers::{decode_trimmed_base64_text, invalid_params};

mod signers;
#[cfg(test)]
mod tests;

/// Maximum integer magnitude exactly representable in IEEE-754 `f64` (`2^53 - 1`).
pub(crate) const MAX_SAFE_INTEGER: i64 = (1i64 << 53) - 1;

/// Context supplied when converting RPC parameters.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConversionContext {
    pub address_version: u8,
}

impl ConversionContext {
    pub(crate) const fn new(address_version: u8) -> Self {
        Self { address_version }
    }
}

/// Trait implemented by types that can be constructed from a JSON-RPC value.
pub(crate) trait RpcConvertible: Sized {
    fn from_token(token: &Value, ctx: &ConversionContext) -> Result<Self, RpcError>;
}

pub(crate) struct ParameterConverter;

impl ParameterConverter {
    pub(crate) fn convert<T: RpcConvertible>(
        token: &Value,
        ctx: &ConversionContext,
    ) -> Result<T, RpcError> {
        T::from_token(token, ctx)
    }
}

impl RpcConvertible for String {
    fn from_token(token: &Value, _ctx: &ConversionContext) -> Result<Self, RpcError> {
        expect_string(token, "Expected string value")
    }
}

impl RpcConvertible for bool {
    fn from_token(token: &Value, _ctx: &ConversionContext) -> Result<Self, RpcError> {
        Ok(value_as_boolean(token))
    }
}

macro_rules! impl_numeric_convertible {
    ($($ty:ty),+) => {
        $(
            #[allow(trivial_numeric_casts)]
            impl RpcConvertible for $ty {
                fn from_token(token: &Value, _ctx: &ConversionContext) -> Result<Self, RpcError> {
                    let value = numeric_from_token(token)?;
                    if value.is_nan() || value.is_infinite() {
                        return Err(invalid_params(format!(
                            "Invalid numeric value: {}",
                            value_to_string_display(token)
                        )));
                    }

                    #[allow(trivial_numeric_casts)]
                    let min = <$ty>::MIN as f64;
                    #[allow(trivial_numeric_casts)]
                    let max = <$ty>::MAX as f64;
                    if value < min || value > max {
                        return Err(invalid_params(format!("Numeric value out of range for {}: {value}", stringify!($ty))));
                    }

                    if !matches!(stringify!($ty), "f32" | "f64") {
                        let max_safe = MAX_SAFE_INTEGER as f64;
                        if value < -max_safe || value > max_safe {
                            return Err(invalid_params(format!(
                                "Numeric value out of safe range for {}: {value}",
                                stringify!($ty)
                            )));
                        }
                        let rounded = value.round();
                        if (value - rounded).abs() > f64::EPSILON {
                            return Err(invalid_params(format!("Non-integer value for {}: {value}", stringify!($ty))));
                        }
                        return Ok(rounded as $ty);
                    }

                    #[allow(trivial_numeric_casts)]
                    {
                        Ok(value as $ty)
                    }
                }
            }
        )+
    };
}

impl_numeric_convertible!(i8, u8, i16, u16, i32, u32, i64, u64, f64);

impl RpcConvertible for Vec<u8> {
    fn from_token(token: &Value, _ctx: &ConversionContext) -> Result<Self, RpcError> {
        let text = expect_string(token, "Expected Base64 string")?;
        decode_trimmed_base64_text(&text, "Invalid Base64-encoded bytes")
    }
}

impl RpcConvertible for Address {
    fn from_token(token: &Value, ctx: &ConversionContext) -> Result<Self, RpcError> {
        let text = expect_string(token, "Expected address string")?;
        parse_address(&text, ctx.address_version)
    }
}

impl RpcConvertible for Vec<Address> {
    fn from_token(token: &Value, ctx: &ConversionContext) -> Result<Self, RpcError> {
        let array = expect_array(token)?;
        let mut result = Self::with_capacity(array.len());
        for (index, item) in array.iter().enumerate() {
            if item.is_null() {
                return Err(invalid_params(format!(
                    "Null address entry at index {index}"
                )));
            }
            result.push(<Address as RpcConvertible>::from_token(item, ctx)?);
        }
        Ok(result)
    }
}

impl RpcConvertible for BlockHashOrIndex {
    fn from_token(token: &Value, _ctx: &ConversionContext) -> Result<Self, RpcError> {
        number_or_text(
            token,
            "block hash or index",
            0.0,
            f64::from(u32::MAX),
            |index| Self::from_index(index as u32),
            Self::try_parse,
        )
    }
}

impl RpcConvertible for ContractNameOrHashOrId {
    fn from_token(token: &Value, _ctx: &ConversionContext) -> Result<Self, RpcError> {
        number_or_text(
            token,
            "contract identifier",
            f64::from(i32::MIN),
            f64::from(i32::MAX),
            |id| Self::from_id(id as i32),
            Self::try_parse,
        )
    }
}

impl RpcConvertible for Uuid {
    fn from_token(token: &Value, _ctx: &ConversionContext) -> Result<Self, RpcError> {
        let text = expect_string(token, "Expected UUID string")?;
        Self::from_str(text.trim()).map_err(|_| invalid_params(format!("Invalid UUID: {text}")))
    }
}

impl RpcConvertible for SignersAndWitnesses {
    fn from_token(token: &Value, ctx: &ConversionContext) -> Result<Self, RpcError> {
        signers::parse_signers_and_witnesses(token, ctx)
    }
}

impl RpcConvertible for Vec<ContractParameter> {
    fn from_token(token: &Value, _ctx: &ConversionContext) -> Result<Self, RpcError> {
        let array = expect_array(token)?;
        let mut parameters = Self::with_capacity(array.len());
        for (index, item) in array.iter().enumerate() {
            if item.is_null() {
                return Err(invalid_params(format!(
                    "Invalid contract parameter at index {index}"
                )));
            }
            let parameter = ContractParameter::from_json(item).map_err(|e| {
                invalid_params(format!("Invalid contract parameter at index {index}: {e}"))
            })?;
            parameters.push(parameter);
        }
        Ok(parameters)
    }
}

/// A JSON number in `token` as a whole number within `min..=max`, mapped by
/// `from_number`, or a string parsed by `from_text`. A non-finite, fractional
/// or out-of-range number, an unparsable string or any other token is an
/// invalid `{what}`.
fn number_or_text<T>(
    token: &Value,
    what: &str,
    min: f64,
    max: f64,
    from_number: impl Fn(f64) -> T,
    from_text: fn(&str) -> Option<T>,
) -> Result<T, RpcError> {
    let invalid = || {
        invalid_params(format!(
            "Invalid {what}: {}",
            value_to_string_display(token)
        ))
    };
    match token {
        Value::Number(num) => {
            let Some(value) = num.as_f64() else {
                return Err(invalid());
            };
            let rounded = value.round();
            if !value.is_finite()
                || (value - rounded).abs() > f64::EPSILON
                || !(min..=max).contains(&rounded)
            {
                return Err(invalid());
            }
            Ok(from_number(rounded))
        }
        Value::String(text) => {
            from_text(text).ok_or_else(|| invalid_params(format!("Invalid {what}: {text}")))
        }
        _ => Err(invalid_params(format!("Expected {what}"))),
    }
}

pub(super) fn parse_address(text: &str, address_version: u8) -> Result<Address, RpcError> {
    UInt160::parse_hash_or_address(text, address_version)
        .map(|hash| Address::new(hash, address_version))
        .ok_or_else(|| invalid_params(format!("Invalid address: {text}")))
}

pub(super) fn parse_uint160(text: &str) -> Result<UInt160, RpcError> {
    UInt160::parse(text).map_err(|_| invalid_params(format!("Invalid UInt160 value: {text}")))
}

#[inline]
fn value_as_boolean(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        // Matches C# `JToken.AsBoolean()` semantics: arrays/objects are always truthy.
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[inline]
fn value_to_string_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub(super) fn expect_array(token: &Value) -> Result<&[Value], RpcError> {
    token
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid_params("Expected JSON array"))
}

pub(super) fn expect_object(token: &Value) -> Result<&Map<String, Value>, RpcError> {
    token
        .as_object()
        .ok_or_else(|| invalid_params("Expected JSON object"))
}

pub(super) fn expect_string(
    token: &Value,
    context: impl Into<String>,
) -> Result<String, RpcError> {
    token
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| invalid_params(context.into()))
}

pub(super) fn numeric_from_token(token: &Value) -> Result<f64, RpcError> {
    match token {
        Value::String(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Ok(0.0);
            }
            trimmed
                .parse::<f64>()
                .map_err(|_| invalid_params("Expected numeric value"))
        }
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| invalid_params("Expected numeric value")),
        _ => Err(invalid_params("Expected numeric value")),
    }
}
