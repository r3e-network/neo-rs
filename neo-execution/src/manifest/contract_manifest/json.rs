use super::{ContractManifest, MAX_MANIFEST_LENGTH};
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::manifest::{
    ContractAbi, ContractEventDescriptor, ContractGroup, ContractMethodDescriptor,
    ContractParameterDefinition, ContractPermission, ContractPermissionDescriptor,
    WildCardContainer,
};
use neo_cryptography::{Base64, ECCurve, ECPoint, Hex};
use neo_primitives::ContractParameterType;
use neo_primitives::codec::json::{parse_strict_bytes_default, write_csharp_json_value};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

impl ContractManifest {
    /// Converts the manifest to JSON.
    pub fn to_json(&self) -> Result<Value> {
        serde_json::to_value(self).map_err(|e| Error::serialization(e.to_string()))
    }

    /// Creates a manifest from a JSON string.
    pub fn from_json_str(json: &str) -> Result<Self> {
        Self::parse_bytes(json.as_bytes())
    }

    /// Alias to maintain backwards compatibility with older code paths.
    pub fn from_json(json: &str) -> Result<Self> {
        Self::from_json_str(json)
    }

    /// Parses a contract manifest from JSON.
    /// This is an alias for `from_json_str` to match C# `ContractManifest.Parse` exactly.
    pub fn parse(json: &str) -> Result<Self> {
        Self::from_json_str(json)
    }

    /// Parses a contract manifest from UTF-8 JSON bytes matching C# `ContractManifest.Parse(ReadOnlySpan<byte>)`.
    pub fn parse_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_MANIFEST_LENGTH {
            return Err(Error::invalid_data(format!(
                "Manifest exceeds maximum allowed length of {MAX_MANIFEST_LENGTH} bytes"
            )));
        }
        let value = parse_strict_bytes_default(bytes, 64)
            .map_err(|e| Error::serialization(format!("Invalid manifest JSON: {e}")))?;
        let obj = value
            .as_object()
            .ok_or_else(|| Error::serialization("Manifest root must be a JSON object"))?;
        Self::from_json_object(obj)
    }

    /// Converts a manifest from a parsed JSON object matching C# `ContractManifest.FromJson`.
    pub fn from_json_object(obj: &Map<String, Value>) -> Result<Self> {
        let name = required_string(obj, "name")?;
        if name.is_empty() {
            return Err(Error::invalid_data("Name in ContractManifest is empty"));
        }

        let groups = match optional_nullable(obj, "groups") {
            None => Vec::new(),
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|elem| {
                    let g_obj = elem
                        .as_object()
                        .ok_or_else(|| Error::serialization("Manifest group must be an object"))?;
                    parse_group(g_obj)
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => {
                return Err(Error::serialization(
                    "Manifest groups must be an array or null",
                ));
            }
        };

        let features_obj = obj
            .get("features")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::invalid_data("Features field must be an empty object"))?;
        if !features_obj.is_empty() {
            return Err(Error::invalid_data("Features field must be empty"));
        }

        let supported_standards = match optional_nullable(obj, "supportedstandards") {
            None => Vec::new(),
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|elem| {
                    elem.as_str().map(str::to_owned).ok_or_else(|| {
                        Error::serialization("SupportedStandards entry must be a string")
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => {
                return Err(Error::serialization(
                    "Manifest supportedstandards must be an array or null",
                ));
            }
        };
        if supported_standards.iter().any(String::is_empty) {
            return Err(Error::invalid_data(
                "SupportedStandards in ContractManifest has empty string",
            ));
        }

        let abi_obj = obj
            .get("abi")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::serialization("Manifest abi must be an object"))?;
        let abi = parse_abi(abi_obj)?;

        let permissions = match optional_nullable(obj, "permissions") {
            None => Vec::new(),
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|elem| {
                    let p_obj = elem.as_object().ok_or_else(|| {
                        Error::serialization("Manifest permission must be an object")
                    })?;
                    parse_permission(p_obj)
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => {
                return Err(Error::serialization(
                    "Manifest permissions must be an array or null",
                ));
            }
        };

        let trusts_value = obj
            .get("trusts")
            .ok_or_else(|| Error::serialization("Manifest trusts field is required"))?;
        let trusts = parse_wildcard(trusts_value, |elem| {
            let s = elem
                .as_str()
                .ok_or_else(|| Error::serialization("Trust entry must be a string"))?;
            ContractPermissionDescriptor::parse_str(s).map_err(Error::serialization)
        })?;

        let extra = match optional_nullable(obj, "extra") {
            None => None,
            Some(extra_val @ Value::Object(_)) => Some(extra_val.clone()),
            Some(_) => {
                return Err(Error::serialization(
                    "Manifest extra field must be a JSON object or null",
                ));
            }
        };

        let manifest = Self {
            name,
            groups,
            features: HashMap::new(),
            supported_standards,
            abi,
            permissions,
            trusts,
            extra,
        };
        manifest.validate()?;
        Ok(manifest)
    }
}

pub(super) fn parse_extra_bytes(bytes: &[u8]) -> Option<Value> {
    if bytes.is_empty() {
        return None;
    }

    let text = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("ContractManifest extra must be UTF-8: {e}");
            return None;
        }
    };

    if text == "null" {
        None
    } else {
        match parse_strict_bytes_default(bytes, 64) {
            Ok(value) => Some(value),
            Err(e) => {
                tracing::error!("Invalid JSON in manifest extra: {e}");
                None
            }
        }
    }
}

pub(crate) fn encode_extra_csharp_compatible(value: &Value) -> Vec<u8> {
    let mut buf = Vec::new();
    if write_csharp_json_value(value, &mut buf, false).is_ok() {
        return buf;
    }
    neo_vm::JsonSerializer::encode_value_csharp_compatible(value)
}

fn required_string(obj: &Map<String, Value>, key: &str) -> Result<String> {
    let value = obj
        .get(key)
        .ok_or_else(|| Error::serialization(format!("Missing required string field '{key}'")))?;
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::serialization(format!("Field '{key}' must be a JSON string")))
}

fn optional_nullable<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    match obj.get(key) {
        None | Some(Value::Null) => None,
        Some(value) => Some(value),
    }
}

fn try_as_int32(value: &Value) -> Result<i32> {
    let number = value
        .as_f64()
        .ok_or_else(|| Error::serialization("Field 'offset' must be an int32"))?;
    if !number.is_finite()
        || number.fract() != 0.0
        || number < f64::from(i32::MIN)
        || number > f64::from(i32::MAX)
    {
        return Err(Error::serialization("Field 'offset' must be an int32"));
    }
    Ok(number as i32)
}

fn parse_group(obj: &Map<String, Value>) -> Result<ContractGroup> {
    let pubkey_str = required_string(obj, "pubkey")?;
    let pubkey_bytes = Hex::try_decode(&pubkey_str)
        .map_err(|e| Error::invalid_data(format!("Invalid group pubkey hex: {e}")))?;
    let pub_key = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &pubkey_bytes)
        .map_err(|e| Error::invalid_data(format!("Invalid group pubkey: {e}")))?;

    let sig_str = required_string(obj, "signature")?;
    let signature = Base64::decode(&sig_str)
        .map_err(|e| Error::invalid_data(format!("Invalid group signature base64: {e}")))?;
    if signature.len() != 64 {
        return Err(Error::invalid_data(format!(
            "Signature length({}) is not 64",
            signature.len()
        )));
    }
    Ok(ContractGroup::new(pub_key, signature))
}

fn parse_csharp_parameter_type(s: &str) -> Result<ContractParameterType> {
    match s {
        "Any" => Ok(ContractParameterType::Any),
        "Boolean" => Ok(ContractParameterType::Boolean),
        "Integer" => Ok(ContractParameterType::Integer),
        "ByteArray" => Ok(ContractParameterType::ByteArray),
        "String" => Ok(ContractParameterType::String),
        "Hash160" => Ok(ContractParameterType::Hash160),
        "Hash256" => Ok(ContractParameterType::Hash256),
        "PublicKey" => Ok(ContractParameterType::PublicKey),
        "Signature" => Ok(ContractParameterType::Signature),
        "Array" => Ok(ContractParameterType::Array),
        "Map" => Ok(ContractParameterType::Map),
        "InteropInterface" => Ok(ContractParameterType::InteropInterface),
        "Void" => Ok(ContractParameterType::Void),
        _ => {
            if let Ok(byte) = s.parse::<u8>()
                && let Some(parsed) = ContractParameterType::from_byte(byte)
            {
                return Ok(parsed);
            }
            Err(Error::serialization(format!(
                "Invalid ContractParameterType: {s}"
            )))
        }
    }
}

fn parse_param(obj: &Map<String, Value>) -> Result<ContractParameterDefinition> {
    let name = required_string(obj, "name")?;
    if name.is_empty() {
        return Err(Error::invalid_data(
            "Name in ContractParameterDefinition is empty",
        ));
    }
    let type_str = required_string(obj, "type")?;
    let param_type = parse_csharp_parameter_type(&type_str)?;
    if param_type == ContractParameterType::Void {
        return Err(Error::invalid_data(
            "ContractParameterDefinition type cannot be Void",
        ));
    }
    ContractParameterDefinition::new(name, param_type).map_err(Error::invalid_data)
}

fn parse_params_array(obj: &Map<String, Value>) -> Result<Vec<ContractParameterDefinition>> {
    let params_arr = obj
        .get("parameters")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::serialization("Field 'parameters' must be a JSON array"))?;
    let mut seen_names = HashSet::new();
    let mut params = Vec::with_capacity(params_arr.len());
    for elem in params_arr {
        let p_obj = elem
            .as_object()
            .ok_or_else(|| Error::serialization("Parameter entry must be a JSON object"))?;
        let param = parse_param(p_obj)?;
        if !seen_names.insert(param.name.clone()) {
            return Err(Error::invalid_data(format!(
                "Duplicate parameter name '{}'",
                param.name
            )));
        }
        params.push(param);
    }
    Ok(params)
}

fn parse_method(obj: &Map<String, Value>) -> Result<ContractMethodDescriptor> {
    let name = required_string(obj, "name")?;
    if name.is_empty() {
        return Err(Error::invalid_data(
            "Name in ContractMethodDescriptor is empty",
        ));
    }
    let parameters = parse_params_array(obj)?;
    let ret_str = required_string(obj, "returntype")?;
    let return_type = parse_csharp_parameter_type(&ret_str)?;
    let offset_val = obj
        .get("offset")
        .ok_or_else(|| Error::serialization("Missing required integer field 'offset'"))?;
    let offset = try_as_int32(offset_val)?;
    if offset < 0 {
        return Err(Error::invalid_data(format!(
            "Offset({offset}) in ContractMethodDescriptor is not valid"
        )));
    }
    let safe = obj
        .get("safe")
        .ok_or_else(|| Error::serialization("Missing required boolean field 'safe'"))?
        .as_bool()
        .ok_or_else(|| Error::serialization("Field 'safe' must be a boolean"))?;
    ContractMethodDescriptor::new(name, parameters, return_type, offset, safe)
        .map_err(Error::invalid_data)
}

fn parse_event(obj: &Map<String, Value>) -> Result<ContractEventDescriptor> {
    let name = required_string(obj, "name")?;
    if name.is_empty() {
        return Err(Error::invalid_data(
            "Name in ContractEventDescriptor is empty",
        ));
    }
    let parameters = parse_params_array(obj)?;
    ContractEventDescriptor::new(name, parameters).map_err(Error::invalid_data)
}

fn parse_abi(obj: &Map<String, Value>) -> Result<ContractAbi> {
    let methods = match optional_nullable(obj, "methods") {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|elem| {
                let m_obj = elem
                    .as_object()
                    .ok_or_else(|| Error::serialization("ABI method entry must be an object"))?;
                parse_method(m_obj)
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => {
            return Err(Error::serialization("ABI methods must be an array or null"));
        }
    };
    if methods.is_empty() {
        return Err(Error::invalid_data("Methods in ContractAbi is empty"));
    }

    let events = match optional_nullable(obj, "events") {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|elem| {
                let e_obj = elem
                    .as_object()
                    .ok_or_else(|| Error::serialization("ABI event entry must be an object"))?;
                parse_event(e_obj)
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => {
            return Err(Error::serialization("ABI events must be an array or null"));
        }
    };
    Ok(ContractAbi::new(methods, events))
}

fn parse_wildcard<T, F>(value: &Value, mut selector: F) -> Result<WildCardContainer<T>>
where
    F: FnMut(&Value) -> Result<T>,
{
    match value {
        Value::String(s) => {
            if s == "*" {
                Ok(WildCardContainer::create_wildcard())
            } else {
                Err(Error::serialization(format!("Invalid wildcard('{s}')")))
            }
        }
        Value::Array(arr) => {
            let mut items = Vec::with_capacity(arr.len());
            for elem in arr {
                if elem.is_null() {
                    return Err(Error::serialization(
                        "Wildcard container element cannot be null",
                    ));
                }
                items.push(selector(elem)?);
            }
            Ok(WildCardContainer::create(items))
        }
        _ => Err(Error::serialization("Invalid json type for wildcard")),
    }
}

fn parse_permission(obj: &Map<String, Value>) -> Result<ContractPermission> {
    let contract_str = required_string(obj, "contract")?;
    let contract =
        ContractPermissionDescriptor::parse_str(&contract_str).map_err(Error::serialization)?;
    let methods_val = obj
        .get("methods")
        .ok_or_else(|| Error::serialization("Missing required field 'methods' in permission"))?;
    let methods = parse_wildcard(methods_val, |elem| {
        let name = elem
            .as_str()
            .ok_or_else(|| Error::serialization("Permission method entry must be a string"))?;
        if name.is_empty() {
            return Err(Error::invalid_data(
                "Methods in ContractPermission has empty string",
            ));
        }
        Ok(name.to_owned())
    })?;
    if let WildCardContainer::List(ref list) = methods {
        let mut seen = HashSet::new();
        for method in list {
            if !seen.insert(method.as_str()) {
                return Err(Error::invalid_data(
                    "Duplicate method entry in ContractPermission",
                ));
            }
        }
    }
    Ok(ContractPermission::new(contract, methods))
}
