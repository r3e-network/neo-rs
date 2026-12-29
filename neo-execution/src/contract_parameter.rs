//! Contract parameter types for RPC serialization.
//!
//! Implements the full ContractParameter type from C# Neo for contract invocation via RPC.

use neo_cryptography::Base64;
use neo_cryptography::{ECCurve, ECPoint, Hex};
use neo_primitives::{ContractParameterType, UInt160, UInt256};
use num_bigint::BigInt;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value as JsonValue;

/// Represents a contract parameter value.
///
/// The JSON wire form follows C# `ContractParameter.ToJson` exactly: the
/// `"type"` tag is the C# enum name, byte arrays and signatures are Base64
/// strings, integers are decimal strings of any magnitude, hashes are the
/// `"0x"`-prefixed display hex and public keys are compressed hex. A null
/// value (`Any`/`Void`/`InteropInterface`) omits the `"value"` key.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub enum ContractParameterValue {
    /// Boolean value
    Boolean(bool),
    /// Integer value (decimal string in JSON)
    Integer(BigInt),
    /// Byte array value (Base64 string in JSON)
    ByteArray(Vec<u8>),
    /// String value
    String(String),
    /// Hash160 value (20 bytes, reversed-hex string in JSON)
    Hash160(UInt160),
    /// Hash256 value (32 bytes, reversed-hex string in JSON)
    Hash256(UInt256),
    /// Public key value (33 bytes compressed, hex string in JSON)
    PublicKey(Vec<u8>),
    /// Signature value (Base64 string in JSON; C# checks the Base64 only)
    Signature(Vec<u8>),
    /// Array of parameters
    Array(Vec<ContractParameter>),
    /// Map of key-value parameter pairs
    Map(Vec<(ContractParameter, ContractParameter)>),
    /// Typed null parameter (a non-Any/Void/InteropInterface type whose JSON `"value"` is absent or null)
    Null(ContractParameterType),
    /// Void/null type
    Void,
    /// Interop interface (cannot be serialized, only used internally)
    InteropInterface,
    /// Any type (dynamic type)
    Any,
}

/// Represents a contract parameter with a type and value.
///
/// Contract parameters only ever cross a JSON boundary (the RPC surface),
/// so serde delegates to [`Self::to_json`]/[`Self::from_json`] — the serde
/// form IS the C# wire form.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct ContractParameter {
    /// The parameter value
    pub value: ContractParameterValue,
}

impl Serialize for ContractParameter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ContractParameter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let json = JsonValue::deserialize(deserializer)?;
        Self::from_json(&json).map_err(serde::de::Error::custom)
    }
}

/// Decodes the Base64 text of a `ByteArray`/`Signature` JSON value.
fn decode_base64_value(value: &JsonValue, what: &str) -> Result<Vec<u8>, String> {
    let text = value
        .as_str()
        .ok_or_else(|| format!("Invalid {what}, expected Base64 string"))?;
    Base64::try_decode(text).map_err(|_| format!("Invalid Base64 string for {what}"))
}

impl ContractParameter {
    /// Creates a new contract parameter.
    pub fn new(value: ContractParameterValue) -> Self {
        Self { value }
    }

    /// Creates a contract parameter from JSON.
    ///
    /// JSON forms follow C# `ContractParameter.FromJson`: hashes are
    /// reversed-hex strings, byte arrays and signatures are Base64,
    /// integers are decimal strings of any magnitude and a map is an array of
    /// `{"key", "value"}` objects.
    ///
    /// Expected JSON format:
    /// ```json
    /// {
    ///   "type": "Boolean",
    ///   "value": true
    /// }
    /// ```
    ///
    /// Supported types: Boolean, Integer, ByteArray, String, Hash160, Hash256,
    /// PublicKey, Signature, Array, Map, Void, Any
    ///
    /// [`Self::to_json`] is the exact inverse of this method.
    pub fn from_json(json: &JsonValue) -> Result<Self, String> {
        Self::from_json_depth(json, 0)
    }

    fn from_json_depth(json: &JsonValue, depth: usize) -> Result<Self, String> {
        const MAX_CONTRACT_PARAMETER_JSON_DEPTH: usize = 64;
        const MAX_INTEGER_DECIMAL_LEN: usize = 1024;

        if depth > MAX_CONTRACT_PARAMETER_JSON_DEPTH {
            return Err("ContractParameter nesting depth exceeds maximum".to_string());
        }

        let type_str = json["type"]
            .as_str()
            .ok_or_else(|| "Missing 'type' field".to_string())?;
        let param_type = match type_str {
            "Any" => ContractParameterType::Any,
            "Boolean" => ContractParameterType::Boolean,
            "Integer" => ContractParameterType::Integer,
            "ByteArray" => ContractParameterType::ByteArray,
            "String" => ContractParameterType::String,
            "Hash160" => ContractParameterType::Hash160,
            "Hash256" => ContractParameterType::Hash256,
            "PublicKey" => ContractParameterType::PublicKey,
            "Signature" => ContractParameterType::Signature,
            "Array" => ContractParameterType::Array,
            "Map" => ContractParameterType::Map,
            "InteropInterface" => ContractParameterType::InteropInterface,
            "Void" => ContractParameterType::Void,
            _ => {
                let end = type_str.floor_char_boundary(128);
                let shown = if end < type_str.len() {
                    format!("{}...", &type_str[..end])
                } else {
                    type_str.to_string()
                };
                return Err(format!("Unknown contract parameter type: {shown}"));
            }
        };

        let value_json = &json["value"];

        match param_type {
            ContractParameterType::Any => {
                if !value_json.is_null() {
                    return Err("Type 'Any' cannot have a non-null value".to_string());
                }
                return Ok(Self::new(ContractParameterValue::Any));
            }
            ContractParameterType::Void => {
                if !value_json.is_null() {
                    return Err("Type 'Void' cannot have a non-null value".to_string());
                }
                return Ok(Self::new(ContractParameterValue::Void));
            }
            ContractParameterType::InteropInterface => {
                if !value_json.is_null() {
                    return Err("Type 'InteropInterface' cannot have a non-null value".to_string());
                }
                return Ok(Self::new(ContractParameterValue::InteropInterface));
            }
            other if value_json.is_null() => {
                return Ok(Self::new(ContractParameterValue::Null(other)));
            }
            _ => {}
        }

        let value = match param_type {
            ContractParameterType::Boolean => {
                let v = value_json
                    .as_bool()
                    .ok_or_else(|| "Invalid boolean value".to_string())?;
                ContractParameterValue::Boolean(v)
            }
            ContractParameterType::Integer => {
                // C#: BigInteger.Parse(value.AsString()) - a decimal string or a
                // JSON number, of any magnitude.
                let text = match value_json {
                    JsonValue::String(text) => text.clone(),
                    number @ JsonValue::Number(_) => number.to_string(),
                    _ => return Err("Invalid integer value".to_string()),
                };
                if text.len() > MAX_INTEGER_DECIMAL_LEN {
                    return Err("Integer string exceeds maximum length".to_string());
                }
                let v = BigInt::parse_bytes(text.as_bytes(), 10)
                    .ok_or_else(|| format!("Invalid integer value: {text}"))?;
                ContractParameterValue::Integer(v)
            }
            ContractParameterType::ByteArray => {
                let bytes = decode_base64_value(value_json, "byte array")?;
                ContractParameterValue::ByteArray(bytes)
            }
            ContractParameterType::String => {
                let v = value_json
                    .as_str()
                    .ok_or_else(|| "Invalid string value".to_string())?
                    .to_string();
                ContractParameterValue::String(v)
            }
            // The JSON text is the big-endian display form; `parse` reverses it
            // into the little-endian bytes the contract receives.
            ContractParameterType::Hash160 => {
                let hash = value_json
                    .as_str()
                    .and_then(|text| UInt160::parse(text).ok())
                    .ok_or_else(|| {
                        "Invalid Hash160, expected 0x-prefixed hex string".to_string()
                    })?;
                ContractParameterValue::Hash160(hash)
            }
            ContractParameterType::Hash256 => {
                let hash = value_json
                    .as_str()
                    .and_then(|text| UInt256::parse(text).ok())
                    .ok_or_else(|| {
                        "Invalid Hash256, expected 0x-prefixed hex string".to_string()
                    })?;
                ContractParameterValue::Hash256(hash)
            }
            // C#: ECPoint.Parse(value, Secp256r1) reads a compressed or an
            // uncompressed point; the contract receives its compressed form.
            ContractParameterType::PublicKey => {
                let hex_str = value_json
                    .as_str()
                    .ok_or_else(|| "Invalid PublicKey, expected hex string".to_string())?;
                let bytes = Hex::try_decode(hex_str)
                    .map_err(|_| "Invalid hex string for PublicKey".to_string())?;
                // C# DecodePoint reads the prefix first: 0x02/0x03 for a
                // compressed point, 0x04 for an uncompressed one.
                let prefix_ok = match bytes.first() {
                    Some(0x02 | 0x03) => bytes.len() == 33,
                    Some(0x04) => bytes.len() == 65,
                    _ => false,
                };
                if !prefix_ok {
                    return Err("Invalid PublicKey: expected a 33-byte compressed or a 65-byte uncompressed point".to_string());
                }
                let point = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &bytes)
                    .map_err(|error| format!("Invalid PublicKey: {error}"))?;
                ContractParameterValue::PublicKey(point.to_bytes())
            }
            ContractParameterType::Signature => {
                let bytes = decode_base64_value(value_json, "signature")?;
                ContractParameterValue::Signature(bytes)
            }
            ContractParameterType::Array => {
                let arr = value_json
                    .as_array()
                    .ok_or_else(|| "Invalid Array, expected JSON array".to_string())?;
                let params: Result<Vec<_>, _> = arr
                    .iter()
                    .map(|elem| Self::from_json_depth(elem, depth + 1))
                    .collect();
                ContractParameterValue::Array(params?)
            }
            ContractParameterType::Map => {
                let arr = value_json.as_array().ok_or_else(|| {
                    "Invalid Map, expected JSON array of {key, value} entries".to_string()
                })?;
                let pairs: Result<Vec<_>, String> = arr
                    .iter()
                    .map(|entry| {
                        let key = Self::from_json_depth(&entry["key"], depth + 1)?;
                        let value = Self::from_json_depth(&entry["value"], depth + 1)?;
                        Ok((key, value))
                    })
                    .collect();
                ContractParameterValue::Map(pairs?)
            }
            ContractParameterType::Void
            | ContractParameterType::Any
            | ContractParameterType::InteropInterface => unreachable!("handled above"),
        };

        Ok(Self::new(value))
    }

    /// Converts the contract parameter to JSON.
    pub fn to_json(&self) -> JsonValue {
        match &self.value {
            ContractParameterValue::Boolean(v) => serde_json::json!({
                "type": "Boolean",
                "value": v
            }),
            ContractParameterValue::Integer(v) => serde_json::json!({
                "type": "Integer",
                "value": v.to_string()
            }),
            ContractParameterValue::ByteArray(v) => serde_json::json!({
                "type": "ByteArray",
                "value": Base64::encode(v)
            }),
            ContractParameterValue::String(v) => serde_json::json!({
                "type": "String",
                "value": v
            }),
            ContractParameterValue::Hash160(v) => serde_json::json!({
                "type": "Hash160",
                "value": v.to_string()
            }),
            ContractParameterValue::Hash256(v) => serde_json::json!({
                "type": "Hash256",
                "value": v.to_string()
            }),
            ContractParameterValue::PublicKey(v) => serde_json::json!({
                "type": "PublicKey",
                "value": Hex::encode(v)
            }),
            ContractParameterValue::Signature(v) => serde_json::json!({
                "type": "Signature",
                "value": Base64::encode(v)
            }),
            ContractParameterValue::Array(v) => serde_json::json!({
                "type": "Array",
                "value": v.iter().map(ContractParameter::to_json).collect::<Vec<_>>()
            }),
            ContractParameterValue::Map(v) => serde_json::json!({
                "type": "Map",
                "value": v
                    .iter()
                    .map(|(k, val)| serde_json::json!({"key": k.to_json(), "value": val.to_json()}))
                    .collect::<Vec<_>>()
            }),
            ContractParameterValue::Null(param_type) => serde_json::json!({
                "type": param_type.as_str()
            }),
            ContractParameterValue::Void => serde_json::json!({
                "type": "Void"
            }),
            ContractParameterValue::InteropInterface => serde_json::json!({
                "type": "InteropInterface"
            }),
            ContractParameterValue::Any => serde_json::json!({
                "type": "Any"
            }),
        }
    }

    /// Creates a boolean parameter.
    pub fn boolean(value: bool) -> Self {
        Self::new(ContractParameterValue::Boolean(value))
    }

    /// Creates an integer parameter.
    pub fn integer(value: BigInt) -> Self {
        Self::new(ContractParameterValue::Integer(value))
    }

    /// Creates a byte array parameter.
    pub fn byte_array(value: Vec<u8>) -> Self {
        Self::new(ContractParameterValue::ByteArray(value))
    }

    /// Creates a string parameter.
    pub fn string(value: String) -> Self {
        Self::new(ContractParameterValue::String(value))
    }

    /// Creates a hash160 parameter.
    pub fn hash160(value: UInt160) -> Self {
        Self::new(ContractParameterValue::Hash160(value))
    }

    /// Creates a hash256 parameter.
    pub fn hash256(value: UInt256) -> Self {
        Self::new(ContractParameterValue::Hash256(value))
    }

    /// Creates an array parameter.
    pub fn array(value: Vec<ContractParameter>) -> Self {
        Self::new(ContractParameterValue::Array(value))
    }

    /// Creates a map parameter.
    pub fn map(value: Vec<(ContractParameter, ContractParameter)>) -> Self {
        Self::new(ContractParameterValue::Map(value))
    }

    /// Creates a void parameter.
    pub fn void() -> Self {
        Self::new(ContractParameterValue::Void)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_from_json() {
        let json = serde_json::json!({"type": "Boolean", "value": true});
        let param = ContractParameter::from_json(&json).unwrap();
        assert_eq!(param.to_json(), json);
    }

    #[test]
    fn integer_from_json() {
        for value in ["12345", "-7", "1180591620717411303424"] {
            let json = serde_json::json!({"type": "Integer", "value": value});
            let param = ContractParameter::from_json(&json).unwrap();
            assert_eq!(
                param.value,
                ContractParameterValue::Integer(value.parse().unwrap())
            );
            assert_eq!(param.to_json(), json);
        }
        assert_eq!(
            ContractParameter::from_json(&serde_json::json!({"type": "Integer", "value": -7}))
                .unwrap()
                .value,
            ContractParameterValue::Integer((-7).into())
        );
    }

    #[test]
    fn integer_from_json_rejects_non_integers() {
        for value in ["1.5", "", "0x10", "abc"] {
            let json = serde_json::json!({"type": "Integer", "value": value});
            assert!(
                ContractParameter::from_json(&json).is_err(),
                "{value} must not parse"
            );
        }
    }

    #[test]
    fn byte_array_from_json() {
        let json = serde_json::json!({"type": "ByteArray", "value": "aGVsbG8="});
        let param = ContractParameter::from_json(&json).unwrap();
        assert_eq!(
            param.value,
            ContractParameterValue::ByteArray(b"hello".to_vec())
        );
        assert_eq!(param.to_json(), json);
    }

    #[test]
    fn byte_array_from_json_rejects_hex() {
        // C# reads Convert.FromBase64String("68656c6c6f"): the length is not a
        // multiple of four, so hex input is an error rather than a guess.
        let json = serde_json::json!({"type": "ByteArray", "value": "68656c6c6f"});
        assert!(ContractParameter::from_json(&json).is_err());
    }

    #[test]
    fn signature_from_json_checks_the_base64_only() {
        // C# reads Convert.FromBase64String: the length is whatever was sent.
        let bytes = [0xAB; 63];
        let json = serde_json::json!({"type": "Signature", "value": Base64::encode(bytes)});
        let param = ContractParameter::from_json(&json).unwrap();
        assert_eq!(
            param.value,
            ContractParameterValue::Signature(bytes.to_vec())
        );
        assert_eq!(param.to_json(), json);

        let json = serde_json::json!({"type": "Signature", "value": "aGVsbG8"});
        assert!(ContractParameter::from_json(&json).is_err());
    }

    #[test]
    fn public_key_from_json_takes_either_encoding() {
        // The secp256r1 generator: its Y is odd, so the compressed prefix is 0x03.
        const X: &str = "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";
        const Y: &str = "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
        let compressed = ContractParameter::from_json(
            &serde_json::json!({"type": "PublicKey", "value": format!("03{X}")}),
        )
        .unwrap();
        assert_eq!(
            compressed.to_json(),
            serde_json::json!({"type": "PublicKey", "value": format!("03{X}")})
        );
        // An uncompressed point reaches the contract in its compressed form.
        let uncompressed = ContractParameter::from_json(
            &serde_json::json!({"type": "PublicKey", "value": format!("04{X}{Y}")}),
        )
        .unwrap();
        assert_eq!(uncompressed, compressed);

        for bad in [
            format!("04{X}"),
            format!("0x03{X}"),
            "00".repeat(64),
            format!("05{X}"),
        ] {
            let json = serde_json::json!({"type": "PublicKey", "value": bad});
            assert!(ContractParameter::from_json(&json).is_err(), "{bad}");
        }
    }

    #[test]
    fn map_from_json() {
        let json = serde_json::json!({
            "type": "Map",
            "value": [
                {
                    "key": {"type": "String", "value": "a"},
                    "value": {"type": "Integer", "value": "1"}
                }
            ]
        });
        let param = ContractParameter::from_json(&json).unwrap();
        let ContractParameterValue::Map(entries) = &param.value else {
            panic!("Expected Map");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].0.value,
            ContractParameterValue::String("a".to_string())
        );
        assert_eq!(
            entries[0].1.value,
            ContractParameterValue::Integer(1.into())
        );
        assert_eq!(param.to_json(), json);

        let json = serde_json::json!({
            "type": "Map",
            "value": [[{"type": "String", "value": "a"}, {"type": "Integer", "value": "1"}]]
        });
        assert!(ContractParameter::from_json(&json).is_err());
    }

    #[test]
    fn hash_from_json() {
        // The JSON text is big-endian; the contract must receive the same
        // little-endian bytes `UInt160::to_bytes` hands out.
        let address = UInt160::parse("0x0bf916d727c75f2e51e1ab2c476304513da59701").unwrap();
        let json = serde_json::json!({"type": "Hash160", "value": "0x0bf916d727c75f2e51e1ab2c476304513da59701"});
        let param = ContractParameter::from_json(&json).unwrap();
        assert_eq!(param.value, ContractParameterValue::Hash160(address));
        assert_eq!(address.to_bytes()[..3], [0x01, 0x97, 0xA5]);
        assert_eq!(param.to_json(), json);

        let json = serde_json::json!({"type": "Hash256", "value": "0x62fd8ff9b0543aea352257db5b00bbb01d1bc0d2cc665e1f24cf5de0d16ebc7b"});
        let param = ContractParameter::from_json(&json).unwrap();
        assert_eq!(
            param.value,
            ContractParameterValue::Hash256(
                UInt256::parse(
                    "0x62fd8ff9b0543aea352257db5b00bbb01d1bc0d2cc665e1f24cf5de0d16ebc7b"
                )
                .unwrap()
            )
        );
        assert_eq!(param.to_json(), json);

        for bad in ["0x0bf9", "0bf916d727c75f2e51e1ab2c476304513da5970z"] {
            let json = serde_json::json!({"type": "Hash160", "value": bad});
            assert!(ContractParameter::from_json(&json).is_err());
        }
    }

    #[test]
    fn array_from_json() {
        let json = serde_json::json!({
            "type": "Array",
            "value": [
                {"type": "Integer", "value": "1"},
                {"type": "String", "value": "test"}
            ]
        });
        let param = ContractParameter::from_json(&json).unwrap();
        let ContractParameterValue::Array(items) = &param.value else {
            panic!("Expected Array");
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].value, ContractParameterValue::Integer(1.into()));
        assert_eq!(
            items[1].value,
            ContractParameterValue::String("test".to_string())
        );
        assert_eq!(param.to_json(), json);
    }

    #[test]
    fn serde_matches_the_csharp_wire_form() {
        // serde delegates to to_json/from_json, so the serde output must be
        // the C# wire form: decimal-string integers, Base64 byte arrays and
        // omitted values for the null-valued types.
        let params = [
            ContractParameter::boolean(true),
            ContractParameter::integer(BigInt::from(-25)),
            ContractParameter::byte_array(b"hello".to_vec()),
            ContractParameter::string("neo".to_string()),
            ContractParameter::hash160(
                UInt160::parse("0x0bf916d727c75f2e51e1ab2c476304513da59701").unwrap(),
            ),
            ContractParameter::void(),
        ];
        for param in params {
            let via_serde = serde_json::to_value(&param).unwrap();
            assert_eq!(via_serde, param.to_json());
            let round_tripped: ContractParameter = serde_json::from_value(via_serde).unwrap();
            assert_eq!(round_tripped, param);
        }

        let integer = serde_json::to_value(ContractParameter::integer(BigInt::from(-25))).unwrap();
        assert_eq!(integer["value"], "-25");
        let bytes = serde_json::to_value(ContractParameter::byte_array(b"hi".to_vec())).unwrap();
        assert_eq!(bytes["value"], Base64::encode(b"hi"));
        assert_eq!(
            serde_json::to_value(ContractParameter::void()).unwrap(),
            serde_json::json!({"type": "Void"})
        );
    }

    #[test]
    fn nullable_typed_params_and_strict_non_valued_types() {
        for type_name in [
            "Boolean",
            "Integer",
            "ByteArray",
            "String",
            "Hash160",
            "Hash256",
            "PublicKey",
            "Signature",
            "Array",
            "Map",
        ] {
            let omitted = serde_json::json!({"type": type_name});
            let explicit_null = serde_json::json!({"type": type_name, "value": null});
            let p1 = ContractParameter::from_json(&omitted)
                .expect("omitted value must parse as typed null");
            let p2 = ContractParameter::from_json(&explicit_null)
                .expect("null value must parse as typed null");
            assert_eq!(p1, p2);
            assert!(matches!(p1.value, ContractParameterValue::Null(_)));
            assert_eq!(p1.to_json(), omitted);
        }

        for empty_type in ["Any", "Void", "InteropInterface"] {
            assert!(ContractParameter::from_json(&serde_json::json!({"type": empty_type})).is_ok());
            assert!(
                ContractParameter::from_json(
                    &serde_json::json!({"type": empty_type, "value": null})
                )
                .is_ok()
            );
            assert!(
                ContractParameter::from_json(
                    &serde_json::json!({"type": empty_type, "value": "unexpected"})
                )
                .is_err(),
                "{empty_type} with non-null value must fail"
            );
        }
    }

    #[test]
    fn contract_parameter_from_json_rejects_excessive_depth_and_integer_digits() {
        let mut nested = serde_json::json!({"type": "Integer", "value": "1"});
        for _ in 0..70 {
            nested = serde_json::json!({"type": "Array", "value": [nested]});
        }
        assert!(
            ContractParameter::from_json(&nested).is_err(),
            "JSON parameter nested beyond MAX_CONTRACT_PARAMETER_JSON_DEPTH must fail"
        );

        let oversized_digits = format!("1{}", "0".repeat(1_025));
        let oversized_int = serde_json::json!({"type": "Integer", "value": oversized_digits});
        assert!(
            ContractParameter::from_json(&oversized_int).is_err(),
            "JSON integer exceeding MAX_INTEGER_DECIMAL_LEN must fail"
        );
    }
}
