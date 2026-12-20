//! JSON-RPC wire serde for [`StackValue`].
//!
//! The Neo JSON-RPC protocol renders every stack item as a
//! `{"type": ..., "value": ...}` envelope, matching the C# reference
//! implementation. This is the one serde form of [`StackValue`]; the RPC
//! models embed it directly so the wire shape has a single owner.

use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::fmt;

use num_bigint::BigInt;
use num_traits::{FromPrimitive, ToPrimitive};
use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde::ser::{Error as SerError, Serialize, SerializeMap, SerializeSeq, Serializer};

const MAX_STACK_VALUE_JSON_DEPTH: usize = 128;
const MAX_STACK_VALUE_JSON_NODES: usize = 65_536;
const MAX_INTEGER_DECIMAL_LEN: usize = 1024;

use super::{StackItemType, StackValue};
use neo_cryptography::Base64;

impl StackValue {
    /// Returns the C# `StackItemType` tag of this value.
    ///
    /// `Null` is `Any`, `BigInteger` is `Integer` and both interop handles are
    /// `InteropInterface`, exactly as the JSON-RPC wire form reports them.
    #[must_use]
    pub const fn item_type(&self) -> StackItemType {
        match self {
            Self::Null => StackItemType::Any,
            Self::Boolean(_) => StackItemType::Boolean,
            Self::Integer(_) | Self::BigInteger(_) => StackItemType::Integer,
            Self::ByteString(_) => StackItemType::ByteString,
            Self::Buffer(_) => StackItemType::Buffer,
            Self::Array(_) => StackItemType::Array,
            Self::Struct(_) => StackItemType::Struct,
            Self::Map(_) => StackItemType::Map,
            Self::Interop(_) | Self::Iterator(_) => StackItemType::InteropInterface,
            Self::Pointer(_) => StackItemType::Pointer,
        }
    }

    /// Returns the JSON-RPC `type` name of this value.
    #[must_use]
    pub const fn item_type_name(&self) -> &'static str {
        self.item_type().name()
    }
}

/// Renders one map entry as the wire `{"key": ..., "value": ...}` object.
struct MapEntry<'a>(&'a StackValue, &'a StackValue, usize);

impl Serialize for MapEntry<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("key", &DepthBoundedStackValue(self.0, self.2))?;
        map.serialize_entry("value", &DepthBoundedStackValue(self.1, self.2))?;
        map.end()
    }
}

struct DepthBoundedStackValue<'a>(&'a StackValue, usize);

struct DepthBoundedSlice<'a>(&'a [StackValue], usize);

impl Serialize for DepthBoundedSlice<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for item in self.0 {
            seq.serialize_element(&DepthBoundedStackValue(item, self.1))?;
        }
        seq.end()
    }
}

struct DepthBoundedEntries<'a>(&'a [(StackValue, StackValue)], usize);

impl Serialize for DepthBoundedEntries<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for (key, value) in self.0 {
            seq.serialize_element(&MapEntry(key, value, self.1))?;
        }
        seq.end()
    }
}

impl Serialize for DepthBoundedStackValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.1 > MAX_STACK_VALUE_JSON_DEPTH {
            return Err(S::Error::custom(
                "stack value JSON serialization depth exceeds maximum",
            ));
        }
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("type", self.0.item_type_name())?;
        match self.0 {
            StackValue::Null | StackValue::Interop(_) | StackValue::Iterator(_) => {}
            StackValue::Boolean(value) => map.serialize_entry("value", value)?,
            StackValue::Integer(value) => map.serialize_entry("value", &value.to_string())?,
            StackValue::BigInteger(bytes) => {
                map.serialize_entry("value", &BigInt::from_signed_bytes_le(bytes).to_string())?;
            }
            StackValue::ByteString(bytes) | StackValue::Buffer(bytes) => {
                map.serialize_entry("value", &Base64::encode(bytes))?;
            }
            StackValue::Pointer(position) => map.serialize_entry("value", position)?,
            StackValue::Array(items) | StackValue::Struct(items) => {
                map.serialize_key("value")?;
                map.serialize_value(&DepthBoundedSlice(items, self.1 + 1))?;
            }
            StackValue::Map(entries) => {
                map.serialize_key("value")?;
                map.serialize_value(&DepthBoundedEntries(entries, self.1 + 1))?;
            }
        }
        map.end()
    }
}

impl Serialize for StackValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        DepthBoundedStackValue(self, 0).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StackValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut remaining_nodes = MAX_STACK_VALUE_JSON_NODES;
        deserializer.deserialize_map(StackItemVisitor {
            depth: 0,
            remaining_nodes: &mut remaining_nodes,
        })
    }
}

/// Reads the `{"type": ..., "value": ...}` envelope in any field order.
struct StackItemVisitor<'a> {
    depth: usize,
    remaining_nodes: &'a mut usize,
}

impl<'de> DeserializeSeed<'de> for StackItemVisitor<'_> {
    type Value = StackValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for StackItemVisitor<'_> {
    type Value = StackValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON-RPC stack item object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if self.depth > MAX_STACK_VALUE_JSON_DEPTH {
            return Err(A::Error::custom(
                "stack value JSON nesting depth exceeds maximum",
            ));
        }
        if *self.remaining_nodes == 0 {
            return Err(A::Error::custom(
                "stack value JSON node count exceeds maximum",
            ));
        }
        *self.remaining_nodes -= 1;

        let mut kind: Option<String> = None;
        let mut value: Option<RawValue> = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "type" => kind = Some(map.next_value()?),
                "value" => {
                    value = Some(map.next_value_seed(RawValueVisitor {
                        depth: self.depth + 1,
                        remaining_nodes: self.remaining_nodes,
                    })?);
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let kind = kind.ok_or_else(|| A::Error::missing_field("type"))?;
        build_item(&kind, value.unwrap_or(RawValue::None))
            .ok_or_else(|| A::Error::custom(format!("invalid {kind} stack item")))
    }
}

/// A `value` member captured before its `type` is known.
///
/// Nested objects are resolved eagerly: a stack item becomes [`RawValue::Item`]
/// and a `{"key", "value"}` pair becomes [`RawValue::Entry`].
enum RawValue {
    None,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Text(String),
    Seq(Vec<RawValue>),
    Entry(StackValue, Box<RawValue>),
    Item(StackValue),
}

impl RawValue {
    /// Returns the stack item this value holds, if it is one.
    fn into_item(self) -> Option<StackValue> {
        match self {
            Self::Item(item) => Some(item),
            _ => None,
        }
    }
}

struct RawValueVisitor<'a> {
    depth: usize,
    remaining_nodes: &'a mut usize,
}

impl<'de> DeserializeSeed<'de> for RawValueVisitor<'_> {
    type Value = RawValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for RawValueVisitor<'_> {
    type Value = RawValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON-RPC stack item value")
    }

    fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
        Ok(RawValue::None)
    }

    fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
        Ok(RawValue::None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(RawValue::Bool(value))
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(RawValue::Int(value))
    }

    fn visit_i128<E: Error>(self, value: i128) -> Result<Self::Value, E> {
        i64::try_from(value)
            .map(RawValue::Int)
            .map_err(|_| E::custom("integer stack item value overflows i64"))
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(RawValue::Uint(value))
    }

    fn visit_u128<E: Error>(self, value: u128) -> Result<Self::Value, E> {
        u64::try_from(value)
            .map(RawValue::Uint)
            .map_err(|_| E::custom("unsigned integer stack item value overflows u64"))
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok(RawValue::Float(value))
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(RawValue::Text(value.to_string()))
    }

    fn visit_string<E: Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(RawValue::Text(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        if self.depth > MAX_STACK_VALUE_JSON_DEPTH {
            return Err(A::Error::custom(
                "stack value JSON nesting depth exceeds maximum",
            ));
        }
        if *self.remaining_nodes == 0 {
            return Err(A::Error::custom(
                "stack value JSON node count exceeds maximum",
            ));
        }
        *self.remaining_nodes -= 1;
        let mut items = Vec::new();
        while let Some(item) = sequence.next_element_seed(RawValueVisitor {
            depth: self.depth + 1,
            remaining_nodes: self.remaining_nodes,
        })? {
            if *self.remaining_nodes == 0 {
                return Err(A::Error::custom(
                    "stack value JSON node count exceeds maximum",
                ));
            }
            *self.remaining_nodes -= 1;
            items.push(item);
        }
        Ok(RawValue::Seq(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if self.depth > MAX_STACK_VALUE_JSON_DEPTH {
            return Err(A::Error::custom(
                "stack value JSON nesting depth exceeds maximum",
            ));
        }
        if *self.remaining_nodes == 0 {
            return Err(A::Error::custom(
                "stack value JSON node count exceeds maximum",
            ));
        }
        *self.remaining_nodes -= 1;

        let mut kind: Option<String> = None;
        let mut value: Option<RawValue> = None;
        let mut key: Option<StackValue> = None;
        while let Some(field) = map.next_key::<String>()? {
            match field.as_str() {
                "type" => kind = Some(map.next_value()?),
                "value" => {
                    value = Some(map.next_value_seed(RawValueVisitor {
                        depth: self.depth + 1,
                        remaining_nodes: self.remaining_nodes,
                    })?);
                }
                "key" => {
                    key = Some(map.next_value_seed(StackItemVisitor {
                        depth: self.depth + 1,
                        remaining_nodes: self.remaining_nodes,
                    })?);
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        if let Some(kind) = kind {
            return build_item(&kind, value.unwrap_or(RawValue::None))
                .map(RawValue::Item)
                .ok_or_else(|| A::Error::custom(format!("invalid {kind} stack item")));
        }
        match (key, value) {
            (Some(key), Some(value)) => Ok(RawValue::Entry(key, Box::new(value))),
            _ => Err(A::Error::custom("expected a stack item or a map entry")),
        }
    }
}

/// Builds the stack item named by `kind` from its captured `value`.
///
/// Returns `None` when the value does not match the declared type.
fn build_item(kind: &str, value: RawValue) -> Option<StackValue> {
    match kind {
        "Any" => Some(fallback_text_or_null(value)),
        "Boolean" => match value {
            RawValue::Bool(flag) => Some(StackValue::Boolean(flag)),
            _ => None,
        },
        "Integer" => integer_from_raw(value),
        "ByteString" | "Buffer" => {
            let RawValue::Text(text) = value else {
                return None;
            };
            let bytes = Base64::decode(text.trim()).ok()?;
            Some(if kind == "ByteString" {
                StackValue::ByteString(bytes)
            } else {
                StackValue::Buffer(bytes)
            })
        }
        "Array" | "Struct" => {
            let RawValue::Seq(items) = value else {
                return None;
            };
            let items = items
                .into_iter()
                .map(RawValue::into_item)
                .collect::<Option<Vec<_>>>()?;
            Some(if kind == "Array" {
                StackValue::Array(items)
            } else {
                StackValue::Struct(items)
            })
        }
        "Map" => {
            let RawValue::Seq(entries) = value else {
                return None;
            };
            let entries = entries
                .into_iter()
                .map(|entry| match entry {
                    RawValue::Entry(key, value) => Some((key, value.into_item()?)),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(StackValue::Map(entries))
        }
        "Pointer" => match value {
            RawValue::Int(position) => Some(StackValue::Pointer(position)),
            RawValue::Uint(position) => i64::try_from(position).ok().map(StackValue::Pointer),
            _ => None,
        },
        // The wire form carries no handle; the id only matters inside a session.
        "InteropInterface" => Some(StackValue::Interop(0)),
        // Unknown types keep C#'s lenient read: their text is a ByteString.
        _ => Some(fallback_text_or_null(value)),
    }
}

/// Parses an `Integer` value, keeping arbitrary precision as little-endian bytes.
fn integer_from_raw(value: RawValue) -> Option<StackValue> {
    let integer = match value {
        RawValue::Int(value) => BigInt::from(value),
        RawValue::Uint(value) => BigInt::from(value),
        RawValue::Float(value) => BigInt::from_f64(value)?,
        RawValue::Text(text) => {
            let trimmed = text.trim();
            if trimmed.len() > MAX_INTEGER_DECIMAL_LEN {
                return None;
            }
            BigInt::parse_bytes(trimmed.as_bytes(), 10)?
        }
        _ => return None,
    };
    Some(if let Some(value) = integer.to_i64() {
        StackValue::Integer(value)
    } else {
        StackValue::BigInteger(integer.to_signed_bytes_le())
    })
}

fn fallback_text_or_null(value: RawValue) -> StackValue {
    match value {
        RawValue::Text(text) => StackValue::ByteString(text.into_bytes()),
        _ => StackValue::Null,
    }
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};
    use num_bigint::BigInt;

    use super::StackValue;
    use serde_json::json;

    #[test]
    fn renders_the_rpc_type_matrix() {
        let cases = vec![
            (StackValue::Null, json!({"type": "Any"})),
            (
                StackValue::Boolean(true),
                json!({"type": "Boolean", "value": true}),
            ),
            (
                StackValue::Integer(-42),
                json!({"type": "Integer", "value": "-42"}),
            ),
            (
                StackValue::ByteString(vec![1, 2]),
                json!({"type": "ByteString", "value": "AQI="}),
            ),
            (
                StackValue::Buffer(vec![3, 4]),
                json!({"type": "Buffer", "value": "AwQ="}),
            ),
            (
                StackValue::Pointer(7),
                json!({"type": "Pointer", "value": 7}),
            ),
            (
                StackValue::Struct(vec![StackValue::Integer(1)]),
                json!({"type": "Struct", "value": [{"type": "Integer", "value": "1"}]}),
            ),
            (
                StackValue::Map(vec![(
                    StackValue::ByteString(b"k".to_vec()),
                    StackValue::Integer(9),
                )]),
                json!({"type": "Map", "value": [
                    {"key": {"type": "ByteString", "value": "aw=="}, "value": {"type": "Integer", "value": "9"}}
                ]}),
            ),
        ];
        for (item, expected) in cases {
            assert_eq!(serde_json::to_value(&item).unwrap(), expected);
            let parsed: StackValue = serde_json::from_value(expected).unwrap();
            assert_eq!(parsed, item);
        }
    }

    #[test]
    fn interop_handles_carry_no_wire_value() {
        // The handle only matters inside a session, so it never survives a roundtrip.
        for item in [StackValue::Interop(9), StackValue::Iterator(9)] {
            assert_eq!(
                serde_json::to_value(&item).unwrap(),
                json!({"type": "InteropInterface"})
            );
            let parsed: StackValue =
                serde_json::from_value(json!({"type": "InteropInterface"})).unwrap();
            assert_eq!(parsed, StackValue::Interop(0));
        }
    }

    #[test]
    fn keeps_integers_beyond_i64() {
        let text = "115792089237316195423570985008687907853269984665640564039457";
        let expected = BigInt::parse_bytes(text.as_bytes(), 10).unwrap();
        let item = StackValue::BigInteger(expected.to_signed_bytes_le());
        let wire = json!({"type": "Integer", "value": text});
        assert_eq!(serde_json::to_value(&item).unwrap(), wire);
        let parsed: StackValue = serde_json::from_value(wire).unwrap();
        assert_eq!(parsed, item);
        assert_eq!(parsed.to_bigint(), Some(expected));
        assert_eq!(parsed.item_type_name(), "Integer");
    }

    #[test]
    fn reads_fields_in_any_order_and_lenient_numeric_shapes() {
        let parsed: StackValue =
            serde_json::from_value(json!({"value": 42, "type": "Integer"})).unwrap();
        assert_eq!(parsed, StackValue::Integer(42));

        let parsed: StackValue =
            serde_json::from_value(json!({"type": "Integer", "value": 1.5e2})).unwrap();
        assert_eq!(parsed, StackValue::Integer(150));

        // The extra members of a session iterator envelope are ignored.
        let parsed: StackValue = serde_json::from_value(
            json!({"type": "InteropInterface", "id": "7", "interface": "IIterator"}),
        )
        .unwrap();
        assert_eq!(parsed, StackValue::Interop(0));
    }

    #[test]
    fn unknown_types_fall_back_to_text() {
        let parsed: StackValue =
            serde_json::from_value(json!({"type": "Unknown", "value": "hello"})).unwrap();
        assert_eq!(parsed, StackValue::ByteString(b"hello".to_vec()));
        let parsed: StackValue = serde_json::from_value(json!({"type": "Any"})).unwrap();
        assert_eq!(parsed, StackValue::Null);
    }

    #[test]
    fn rejects_malformed_envelopes() {
        assert!(serde_json::from_value::<StackValue>(json!({"value": "1"})).is_err());
        assert!(
            serde_json::from_value::<StackValue>(json!({"type": "Array", "value": 5})).is_err()
        );
        assert!(
            serde_json::from_value::<StackValue>(json!({"type": "Boolean", "value": 5})).is_err()
        );
        assert!(
            serde_json::from_value::<StackValue>(json!({"type": "Integer", "value": "abc"}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<StackValue>(
                json!({"type": "ByteString", "value": "not base64"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<StackValue>(
                json!({"type": "Map", "value": [{"type": "Integer", "value": "1"}]})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<StackValue>(
                json!({"type": "Map", "value": [{"key": {"type": "Any"}}]})
            )
            .is_err()
        );
        assert!(serde_json::from_value::<Vec<StackValue>>(json!([5])).is_err());
    }
}
