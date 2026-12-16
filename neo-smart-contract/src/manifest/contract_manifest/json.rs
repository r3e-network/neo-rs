use super::{ContractManifest, MAX_MANIFEST_LENGTH};
use crate::error::{CoreError as Error, CoreResult as Result};
use crate::manifest::{
    ContractAbi, ContractEventDescriptor, ContractGroup, ContractMethodDescriptor,
    ContractParameterDefinition, ContractPermission, ContractPermissionDescriptor,
    WildCardContainer,
};
use neo_cryptography::{Base64, ECCurve, ECPoint, Hex};
use neo_json::{JObject, JToken};
use neo_primitives::ContractParameterType;
use serde_json::{self, Value};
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
        let token = JToken::parse_bytes(bytes, 64)
            .map_err(|e| Error::serialization(format!("Invalid manifest JSON: {e}")))?;
        let obj = token
            .as_object()
            .ok_or_else(|| Error::serialization("Manifest root must be a JSON object"))?;
        Self::from_jobject(obj)
    }

    /// Converts a manifest from a parsed [`neo_json::JObject`] matching C# `ContractManifest.FromJson`.
    pub fn from_jobject(obj: &JObject) -> Result<Self> {
        let name = required_jstring(obj, "name")?;
        if name.is_empty() {
            return Err(Error::invalid_data("Name in ContractManifest is empty"));
        }

        let groups = match optional_nullable_jtoken(obj, "groups") {
            None => Vec::new(),
            Some(JToken::Array(arr)) => {
                arr.children()
                    .iter()
                    .map(|elem| {
                        let g_obj = elem.as_ref().and_then(JToken::as_object).ok_or_else(|| {
                            Error::serialization("Manifest group must be an object")
                        })?;
                        parse_group_from_jobject(g_obj)
                    })
                    .collect::<Result<Vec<_>>>()?
            }
            Some(_) => {
                return Err(Error::serialization(
                    "Manifest groups must be an array or null",
                ));
            }
        };

        let features_token = obj
            .get("features")
            .ok_or_else(|| Error::invalid_data("Features field must be an empty object"))?;
        let features_obj = features_token
            .as_object()
            .ok_or_else(|| Error::invalid_data("Features field must be an empty object"))?;
        if !features_obj.is_empty() {
            return Err(Error::invalid_data("Features field must be empty"));
        }

        let supported_standards = match optional_nullable_jtoken(obj, "supportedstandards") {
            None => Vec::new(),
            Some(JToken::Array(arr)) => arr
                .children()
                .iter()
                .map(|elem| {
                    elem.as_ref()
                        .and_then(|t| t.try_as_string().ok())
                        .ok_or_else(|| {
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
            .and_then(JToken::as_object)
            .ok_or_else(|| Error::serialization("Manifest abi must be an object"))?;
        let abi = parse_abi_from_jobject(abi_obj)?;

        let permissions = match optional_nullable_jtoken(obj, "permissions") {
            None => Vec::new(),
            Some(JToken::Array(arr)) => arr
                .children()
                .iter()
                .map(|elem| {
                    let p_obj = elem.as_ref().and_then(JToken::as_object).ok_or_else(|| {
                        Error::serialization("Manifest permission must be an object")
                    })?;
                    parse_permission_from_jobject(p_obj)
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => {
                return Err(Error::serialization(
                    "Manifest permissions must be an array or null",
                ));
            }
        };

        let trusts_token = obj
            .get("trusts")
            .ok_or_else(|| Error::serialization("Manifest trusts field is required"))?;
        let trusts = parse_wildcard_from_jtoken(trusts_token, |elem| {
            let s = elem
                .try_as_string()
                .map_err(|_| Error::serialization("Trust entry must be a string"))?;
            ContractPermissionDescriptor::parse_str(&s).map_err(Error::serialization)
        })?;

        let extra = match optional_nullable_jtoken(obj, "extra") {
            None => None,
            Some(JToken::Object(_)) => {
                let extra_token = obj.get("extra").expect("checked object");
                Some(jtoken_to_serde_value(extra_token))
            }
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
        match JToken::parse_bytes(bytes, 64) {
            Ok(token) => Some(jtoken_to_serde_value(&token)),
            Err(e) => {
                tracing::error!("Invalid JSON in manifest extra: {e}");
                None
            }
        }
    }
}

pub(crate) fn encode_extra_csharp_compatible(value: &Value) -> Vec<u8> {
    if let Ok(token) = serde_value_to_jtoken(value)
        && let Ok(bytes) = token.to_byte_array(false)
    {
        return bytes;
    }
    neo_vm::JsonSerializer::encode_value_csharp_compatible(value)
}

fn serde_value_to_jtoken(value: &Value) -> std::result::Result<JToken, ()> {
    enum Step<'a> {
        Value(&'a Value),
        FinishArray(usize),
        FinishObject(Vec<String>),
    }

    let mut stack = vec![Step::Value(value)];
    let mut built: Vec<Option<JToken>> = Vec::new();
    while let Some(step) = stack.pop() {
        match step {
            Step::Value(v) => match v {
                Value::Null => built.push(None),
                Value::Bool(b) => built.push(Some(JToken::Boolean(*b))),
                Value::Number(n) => {
                    let f = n.as_f64().ok_or(())?;
                    built.push(Some(JToken::Number(f)));
                }
                Value::String(s) => built.push(Some(JToken::String(s.clone()))),
                Value::Array(arr) => {
                    stack.push(Step::FinishArray(arr.len()));
                    for elem in arr.iter().rev() {
                        stack.push(Step::Value(elem));
                    }
                }
                Value::Object(map) => {
                    let keys: Vec<String> = map.keys().cloned().collect();
                    stack.push(Step::FinishObject(keys));
                    for (_, elem) in map.iter().rev() {
                        stack.push(Step::Value(elem));
                    }
                }
            },
            Step::FinishArray(len) => {
                let start = built.len().saturating_sub(len);
                let items: Vec<Option<JToken>> = built.drain(start..).collect();
                built.push(Some(JToken::Array(neo_json::JArray::from_vec(items))));
            }
            Step::FinishObject(keys) => {
                let start = built.len().saturating_sub(keys.len());
                let vals: Vec<Option<JToken>> = built.drain(start..).collect();
                let mut obj = JObject::new();
                for (k, v) in keys.into_iter().zip(vals) {
                    obj.set(k, v);
                }
                built.push(Some(JToken::Object(obj)));
            }
        }
    }
    Ok(built.pop().flatten().unwrap_or(JToken::Null))
}

fn required_jstring(obj: &JObject, key: &str) -> Result<String> {
    let token = obj
        .get(key)
        .ok_or_else(|| Error::serialization(format!("Missing required string field '{key}'")))?;
    token
        .try_as_string()
        .map_err(|_| Error::serialization(format!("Field '{key}' must be a JSON string")))
}

fn optional_nullable_jtoken<'a>(obj: &'a JObject, key: &str) -> Option<&'a JToken> {
    match obj.get(key) {
        None | Some(JToken::Null) => None,
        Some(token) => Some(token),
    }
}

fn parse_group_from_jobject(obj: &JObject) -> Result<ContractGroup> {
    let pubkey_str = required_jstring(obj, "pubkey")?;
    let pubkey_bytes = Hex::try_decode(&pubkey_str)
        .map_err(|e| Error::invalid_data(format!("Invalid group pubkey hex: {e}")))?;
    let pub_key = ECPoint::from_bytes_with_curve(ECCurve::Secp256r1, &pubkey_bytes)
        .map_err(|e| Error::invalid_data(format!("Invalid group pubkey: {e}")))?;

    let sig_str = required_jstring(obj, "signature")?;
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

fn parse_param_from_jobject(obj: &JObject) -> Result<ContractParameterDefinition> {
    let name = required_jstring(obj, "name")?;
    if name.is_empty() {
        return Err(Error::invalid_data(
            "Name in ContractParameterDefinition is empty",
        ));
    }
    let type_str = required_jstring(obj, "type")?;
    let param_type = parse_csharp_parameter_type(&type_str)?;
    if param_type == ContractParameterType::Void {
        return Err(Error::invalid_data(
            "ContractParameterDefinition type cannot be Void",
        ));
    }
    ContractParameterDefinition::new(name, param_type).map_err(Error::invalid_data)
}

fn parse_params_array(obj: &JObject) -> Result<Vec<ContractParameterDefinition>> {
    let params_arr = obj
        .get("parameters")
        .and_then(JToken::as_array)
        .ok_or_else(|| Error::serialization("Field 'parameters' must be a JSON array"))?;
    let mut seen_names = HashSet::new();
    let mut params = Vec::with_capacity(params_arr.len());
    for elem in params_arr.children() {
        let p_obj = elem
            .as_ref()
            .and_then(JToken::as_object)
            .ok_or_else(|| Error::serialization("Parameter entry must be a JSON object"))?;
        let param = parse_param_from_jobject(p_obj)?;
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

fn parse_method_from_jobject(obj: &JObject) -> Result<ContractMethodDescriptor> {
    let name = required_jstring(obj, "name")?;
    if name.is_empty() {
        return Err(Error::invalid_data(
            "Name in ContractMethodDescriptor is empty",
        ));
    }
    let parameters = parse_params_array(obj)?;
    let ret_str = required_jstring(obj, "returntype")?;
    let return_type = parse_csharp_parameter_type(&ret_str)?;
    let offset = obj
        .get("offset")
        .ok_or_else(|| Error::serialization("Missing required integer field 'offset'"))?
        .try_as_int32()
        .map_err(|_| Error::serialization("Field 'offset' must be an int32"))?;
    if offset < 0 {
        return Err(Error::invalid_data(format!(
            "Offset({offset}) in ContractMethodDescriptor is not valid"
        )));
    }
    let safe = obj
        .get("safe")
        .ok_or_else(|| Error::serialization("Missing required boolean field 'safe'"))?
        .try_as_boolean()
        .map_err(|_| Error::serialization("Field 'safe' must be a boolean"))?;
    ContractMethodDescriptor::new(name, parameters, return_type, offset, safe)
        .map_err(Error::invalid_data)
}

fn parse_event_from_jobject(obj: &JObject) -> Result<ContractEventDescriptor> {
    let name = required_jstring(obj, "name")?;
    if name.is_empty() {
        return Err(Error::invalid_data(
            "Name in ContractEventDescriptor is empty",
        ));
    }
    let parameters = parse_params_array(obj)?;
    ContractEventDescriptor::new(name, parameters).map_err(Error::invalid_data)
}

fn parse_abi_from_jobject(obj: &JObject) -> Result<ContractAbi> {
    let methods = match optional_nullable_jtoken(obj, "methods") {
        None => Vec::new(),
        Some(JToken::Array(arr)) => {
            arr.children()
                .iter()
                .map(|elem| {
                    let m_obj = elem.as_ref().and_then(JToken::as_object).ok_or_else(|| {
                        Error::serialization("ABI method entry must be an object")
                    })?;
                    parse_method_from_jobject(m_obj)
                })
                .collect::<Result<Vec<_>>>()?
        }
        Some(_) => {
            return Err(Error::serialization("ABI methods must be an array or null"));
        }
    };
    if methods.is_empty() {
        return Err(Error::invalid_data("Methods in ContractAbi is empty"));
    }

    let events = match optional_nullable_jtoken(obj, "events") {
        None => Vec::new(),
        Some(JToken::Array(arr)) => arr
            .children()
            .iter()
            .map(|elem| {
                let e_obj = elem
                    .as_ref()
                    .and_then(JToken::as_object)
                    .ok_or_else(|| Error::serialization("ABI event entry must be an object"))?;
                parse_event_from_jobject(e_obj)
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => {
            return Err(Error::serialization("ABI events must be an array or null"));
        }
    };
    Ok(ContractAbi::new(methods, events))
}

fn parse_wildcard_from_jtoken<T, F>(token: &JToken, mut selector: F) -> Result<WildCardContainer<T>>
where
    F: FnMut(&JToken) -> Result<T>,
{
    match token {
        JToken::String(s) => {
            if s == "*" {
                Ok(WildCardContainer::create_wildcard())
            } else {
                Err(Error::serialization(format!("Invalid wildcard('{s}')")))
            }
        }
        JToken::Array(arr) => {
            let mut items = Vec::with_capacity(arr.len());
            for elem in arr.children() {
                let item = elem.as_ref().ok_or_else(|| {
                    Error::serialization("Wildcard container element cannot be null")
                })?;
                items.push(selector(item)?);
            }
            Ok(WildCardContainer::create(items))
        }
        _ => Err(Error::serialization("Invalid json type for wildcard")),
    }
}

fn parse_permission_from_jobject(obj: &JObject) -> Result<ContractPermission> {
    let contract_str = required_jstring(obj, "contract")?;
    let contract =
        ContractPermissionDescriptor::parse_str(&contract_str).map_err(Error::serialization)?;
    let methods_token = obj
        .get("methods")
        .ok_or_else(|| Error::serialization("Missing required field 'methods' in permission"))?;
    let methods = parse_wildcard_from_jtoken(methods_token, |elem| {
        let name = elem
            .try_as_string()
            .map_err(|_| Error::serialization("Permission method entry must be a string"))?;
        if name.is_empty() {
            return Err(Error::invalid_data(
                "Methods in ContractPermission has empty string",
            ));
        }
        Ok(name)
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

fn jtoken_to_serde_value(token: &JToken) -> Value {
    match token {
        JToken::Null => Value::Null,
        JToken::Boolean(b) => Value::Bool(*b),
        JToken::Number(n) => {
            if n.fract() == 0.0
                && !(*n == 0.0 && n.is_sign_negative())
                && *n >= (i64::MIN as f64)
                && *n < 9_223_372_036_854_775_808.0
            {
                Value::from(*n as i64)
            } else {
                serde_json::Number::from_f64(*n).map_or(Value::Null, Value::Number)
            }
        }
        JToken::String(s) => Value::String(s.clone()),
        JToken::Array(arr) => Value::Array(
            arr.children()
                .iter()
                .map(|elem| elem.as_ref().map_or(Value::Null, jtoken_to_serde_value))
                .collect(),
        ),
        JToken::Object(obj) => {
            let mut map = serde_json::Map::new();
            for (k, v) in obj.iter() {
                map.insert(
                    k.clone(),
                    v.as_ref().map_or(Value::Null, jtoken_to_serde_value),
                );
            }
            Value::Object(map)
        }
    }
}
