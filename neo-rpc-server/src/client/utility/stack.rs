use neo_cryptography::Base64;
use neo_vm::StackValue;
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use serde_json::{Map, Value};

use super::parsing::{
    fallible_object_array, parse_base64_token, parse_object_array_lossy, parse_u32_token,
};

const MAX_STACK_JSON_DEPTH: usize = 64;
const MAX_DECIMAL_BIGINT_LEN: usize = 128;

/// Converts a `neo-json` representation of an RPC stack item into `neo-vm-rs`.
pub(super) fn stack_item_from_json(json: &Map<String, Value>) -> Result<StackValue, String> {
    stack_item_from_json_with_depth(json, 0)
}

fn stack_item_from_json_with_depth(
    json: &Map<String, Value>,
    depth: usize,
) -> Result<StackValue, String> {
    if depth >= MAX_STACK_JSON_DEPTH {
        return Err(format!(
            "StackItem nesting exceeds maximum depth of {MAX_STACK_JSON_DEPTH}"
        ));
    }
    let item_type = json
        .get("type")
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .ok_or("StackItem entry missing 'type' field")?;

    match item_type.as_str() {
        "Any" => Ok(fallback_text_or_null(json)),
        "Boolean" => {
            let value = json
                .get("value")
                .map(neo_primitives::codec::json::as_csharp_boolean)
                .ok_or("Boolean stack item missing 'value' field")?;
            Ok(StackValue::Boolean(value))
        }
        "Integer" => {
            let value_token = json
                .get("value")
                .ok_or("Integer stack item missing 'value' field")?;
            let text = value_token
                .as_str()
                .map(str::to_owned)
                .ok_or("Integer stack item value must be a string")?;
            if text.len() > MAX_DECIMAL_BIGINT_LEN {
                return Err("Integer stack item exceeds maximum decimal length".to_string());
            }
            let integer = BigInt::parse_bytes(text.as_bytes(), 10)
                .ok_or("Invalid integer stack item value")?;
            Ok(integer_stack_value(integer))
        }
        "ByteString" => parse_base64_stack_value(json, "ByteString", StackValue::ByteString),
        "Buffer" => parse_base64_stack_value(json, "Buffer", StackValue::Buffer),
        "Array" => parse_stack_sequence(json, "Array", StackValue::Array, depth),
        "Struct" => parse_stack_sequence(json, "Struct", StackValue::Struct, depth),
        "Map" => {
            let values = json
                .get("value")
                .and_then(|token| token.as_array())
                .ok_or("Map stack item missing 'value' array")?;
            let mut entries = Vec::with_capacity(values.len());
            for token in values.iter() {
                let obj = token.as_object().ok_or("Map entries must be objects")?;
                let key_obj = obj
                    .get("key")
                    .and_then(|token| token.as_object())
                    .ok_or("Map entry missing 'key' object")?;
                let value_obj = obj
                    .get("value")
                    .and_then(|token| token.as_object())
                    .ok_or("Map entry missing 'value' object")?;
                entries.push((
                    stack_item_from_json_with_depth(key_obj, depth + 1)?,
                    stack_item_from_json_with_depth(value_obj, depth + 1)?,
                ));
            }
            Ok(StackValue::Map(entries))
        }
        "Pointer" => {
            let index_token = json
                .get("value")
                .ok_or("Pointer stack item missing 'value' field")?;
            Ok(StackValue::Pointer(i64::from(parse_u32_token(
                index_token,
                "value",
            )?)))
        }
        "InteropInterface" => Ok(StackValue::Interop(0)),
        _other => Ok(fallback_text_or_null(json)),
    }
}

/// Converts an RPC stack value into its `neo-json` representation.
pub(super) fn stack_item_to_json(item: &StackValue) -> Result<Map<String, Value>, String> {
    stack_item_to_json_with_depth(item, 0)
}

fn stack_item_to_json_with_depth(
    item: &StackValue,
    depth: usize,
) -> Result<Map<String, Value>, String> {
    if depth >= MAX_STACK_JSON_DEPTH {
        return Err(format!(
            "StackValue nesting exceeds maximum depth of {MAX_STACK_JSON_DEPTH}"
        ));
    }
    let mut json = Map::new();
    json.insert(
        "type".to_string(),
        Value::String(stack_value_type_name(item).to_string()),
    );

    match item {
        StackValue::Null | StackValue::Interop(_) | StackValue::Iterator(_) => {}
        StackValue::Boolean(value) => {
            json.insert("value".to_string(), Value::Bool(*value));
        }
        StackValue::Integer(value) => {
            json.insert("value".to_string(), Value::String(value.to_string()));
        }
        StackValue::BigInteger(bytes) => {
            json.insert(
                "value".to_string(),
                Value::String(BigInt::from_signed_bytes_le(bytes).to_string()),
            );
        }
        StackValue::ByteString(bytes) => {
            insert_base64_value(&mut json, bytes);
        }
        StackValue::Buffer(bytes) => {
            insert_base64_value(&mut json, bytes);
        }
        StackValue::Pointer(index) => {
            json.insert(
                "value".to_string(),
                neo_primitives::codec::json::number_value(*index as f64),
            );
        }
        StackValue::Array(items) | StackValue::Struct(items) => {
            json.insert(
                "value".to_string(),
                stack_items_to_json_with_depth(items, depth + 1)?,
            );
        }
        StackValue::Map(entries) => {
            json.insert(
                "value".to_string(),
                fallible_object_array(entries, |entry| {
                    let (key, value) = entry;
                    let mut entry = Map::new();
                    entry.insert(
                        "key".to_string(),
                        Value::Object(stack_item_to_json_with_depth(key, depth + 1)?),
                    );
                    entry.insert(
                        "value".to_string(),
                        Value::Object(stack_item_to_json_with_depth(value, depth + 1)?),
                    );
                    Ok::<_, String>(entry)
                })?,
            );
        }
    }

    Ok(json)
}

pub(crate) fn stack_items_to_json(items: &[StackValue]) -> Result<Value, String> {
    stack_items_to_json_with_depth(items, 0)
}

fn stack_items_to_json_with_depth(items: &[StackValue], depth: usize) -> Result<Value, String> {
    if depth >= MAX_STACK_JSON_DEPTH {
        return Err(format!(
            "StackValue nesting exceeds maximum depth of {MAX_STACK_JSON_DEPTH}"
        ));
    }
    fallible_object_array(items, |item| stack_item_to_json_with_depth(item, depth))
}

pub(crate) fn stack_items_from_json_field(
    json: &Map<String, Value>,
    field: &str,
) -> Vec<StackValue> {
    parse_object_array_lossy(json, field, stack_item_from_json)
}

fn fallback_text_or_null(json: &Map<String, Value>) -> StackValue {
    let value = json.get("value");
    let text = value
        .and_then(neo_primitives::codec::json::as_csharp_string)
        .or_else(|| value.map(std::string::ToString::to_string));

    if let Some(text) = text {
        StackValue::ByteString(text.into_bytes())
    } else {
        StackValue::Null
    }
}

fn parse_base64_stack_value(
    json: &Map<String, Value>,
    type_name: &str,
    make_value: impl FnOnce(Vec<u8>) -> StackValue,
) -> Result<StackValue, String> {
    let value_token = json
        .get("value")
        .ok_or_else(|| format!("{type_name} stack item missing 'value' field"))?;
    let data = parse_base64_token(value_token, "value")?;
    Ok(make_value(data))
}

fn parse_stack_sequence(
    json: &Map<String, Value>,
    type_name: &str,
    make_value: impl FnOnce(Vec<StackValue>) -> StackValue,
    depth: usize,
) -> Result<StackValue, String> {
    let values = json
        .get("value")
        .and_then(|token| token.as_array())
        .ok_or_else(|| format!("{type_name} stack item missing 'value' array"))?;
    let mut items = Vec::with_capacity(values.len());
    for token in values.iter() {
        let obj = token
            .as_object()
            .ok_or_else(|| format!("{type_name} entries must be objects"))?;
        items.push(stack_item_from_json_with_depth(obj, depth + 1)?);
    }
    Ok(make_value(items))
}

fn insert_base64_value(json: &mut Map<String, Value>, bytes: &[u8]) {
    json.insert("value".to_string(), Value::String(Base64::encode(bytes)));
}

pub(super) fn stack_value_to_bigint(value: &StackValue) -> Result<BigInt, String> {
    value
        .to_bigint()
        .ok_or_else(|| format!("Cannot convert {} to Integer", stack_value_type_name(value)))
}

pub(super) fn stack_value_to_bool(value: &StackValue) -> bool {
    value.to_bool()
}

pub(super) fn stack_value_to_string(value: &StackValue) -> Result<String, String> {
    match value {
        StackValue::ByteString(bytes) | StackValue::Buffer(bytes) => {
            String::from_utf8(bytes.clone()).map_err(|err| err.to_string())
        }
        StackValue::Integer(_) | StackValue::BigInteger(_) => {
            Ok(stack_value_to_bigint(value)?.to_string())
        }
        StackValue::Boolean(value) => Ok(value.to_string()),
        _ => Err("Unsupported stack item for string conversion".to_string()),
    }
}

fn integer_stack_value(integer: BigInt) -> StackValue {
    if let Some(value) = integer.to_i64() {
        StackValue::Integer(value)
    } else {
        StackValue::BigInteger(integer.to_signed_bytes_le())
    }
}

fn stack_value_type_name(item: &StackValue) -> &'static str {
    match item {
        StackValue::Null => "Any",
        StackValue::Boolean(_) => "Boolean",
        StackValue::Integer(_) | StackValue::BigInteger(_) => "Integer",
        StackValue::ByteString(_) => "ByteString",
        StackValue::Buffer(_) => "Buffer",
        StackValue::Array(_) => "Array",
        StackValue::Struct(_) => "Struct",
        StackValue::Map(_) => "Map",
        StackValue::Interop(_) | StackValue::Iterator(_) => "InteropInterface",
        StackValue::Pointer(_) => "Pointer",
    }
}
