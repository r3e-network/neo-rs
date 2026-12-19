// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_plugin.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{parse_optional_string_array_strict, token_array};
use serde_json::{Map, Value};

/// Plugin information matching C# `RpcPlugin`
#[derive(Debug, Clone)]
pub struct RpcPlugin {
    /// Plugin name
    pub name: String,

    /// Plugin version
    pub version: String,

    /// Interfaces implemented by the plugin
    pub interfaces: Vec<String>,

    /// Optional category provided by newer nodes (e.g., "Consensus", "Rpc").
    pub category: Option<String>,
}

impl RpcPlugin {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("name".to_string(), Value::String(self.name.clone()));
        json.insert("version".to_string(), Value::String(self.version.clone()));

        json.insert(
            "interfaces".to_string(),
            token_array(&self.interfaces, |name| Value::String(name.clone())),
        );
        if let Some(category) = &self.category {
            json.insert("category".to_string(), Value::String(category.clone()));
        }

        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let name = json
                .get("name")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'name' field")?;

            let version = json
                .get("version")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'version' field")?;

            let interfaces = parse_optional_string_array_strict(
                json,
                "interfaces",
                "Interface entry must be a string",
            )?;

            let category = json
                .get("category")
                .and_then(neo_primitives::codec::json::as_csharp_string);

            Ok(Self {
                name,
                version,
                interfaces,
                category,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(RpcPlugin, RpcPlugin::to_json, RpcPlugin::from_json);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result_array;
    use super::*;

    #[test]
    fn rpc_plugin_roundtrip() {
        let plugin = RpcPlugin {
            name: "RpcServer".into(),
            version: "1.0.0".into(),
            interfaces: vec!["ISmartContract".into(), "IBlock".into()],
            category: Some("Rpc".into()),
        };

        let json = plugin.to_json();
        let parsed = RpcPlugin::from_json(&json).expect("plugin");
        assert_eq!(parsed.name, plugin.name);
        assert_eq!(parsed.version, plugin.version);
        assert_eq!(parsed.interfaces, plugin.interfaces);
        assert_eq!(parsed.category, plugin.category);
    }

    #[test]
    fn rpc_plugin_defaults_to_empty_interfaces() {
        let mut json = Map::new();
        json.insert("name".to_string(), Value::String("Empty".into()));
        json.insert("version".to_string(), Value::String("0.0.1".into()));

        let parsed = RpcPlugin::from_json(&json).expect("plugin");
        assert!(parsed.interfaces.is_empty());
        assert!(parsed.category.is_none());

        json.insert("interfaces".to_string(), Value::Bool(true));
        let parsed = RpcPlugin::from_json(&json).expect("plugin");
        assert!(parsed.interfaces.is_empty());
    }

    #[test]
    fn rpc_plugin_rejects_empty_or_non_string_interface_entries() {
        let mut json = Map::new();
        json.insert("name".to_string(), Value::String("Bad".into()));
        json.insert("version".to_string(), Value::String("0.0.1".into()));

        let empty_slot = vec![Value::Null];
        json.insert("interfaces".to_string(), Value::Array(empty_slot));
        let err = RpcPlugin::from_json(&json).expect_err("empty slot should fail");
        assert_eq!(err.data(), Some("Interface entry must be a string"));

        json.insert(
            "interfaces".to_string(),
            Value::Array(vec![neo_primitives::codec::json::number_value(1.0)]),
        );
        let err = RpcPlugin::from_json(&json).expect_err("non-string should fail");
        assert_eq!(err.data(), Some("Interface entry must be a string"));
    }

    #[test]
    fn plugins_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result_array("listpluginsasync") else {
            return;
        };
        let parsed = expected
            .iter()
            .filter(|entry| !entry.is_null())
            .filter_map(|token| token.as_object())
            .filter_map(|obj| RpcPlugin::from_json(obj).ok())
            .collect::<Vec<_>>();
        let actual = parsed
            .iter()
            .map(|plugin| Value::Object(plugin.to_json()))
            .collect::<Vec<_>>();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn serde_roundtrips_without_category_and_with_missing_interfaces() {
        let plugin = RpcPlugin {
            name: "RpcServer".into(),
            version: "1.0.0".into(),
            interfaces: vec![],
            category: None,
        };
        let encoded = serde_json::to_value(&plugin).expect("serialize");
        assert!(encoded.get("category").is_none());

        let parsed: RpcPlugin = serde_json::from_str(r#"{"name":"Minimal","version":"3.11.2"}"#)
            .expect("deserialize without interfaces");
        assert_eq!(parsed.name, "Minimal");
        assert!(parsed.interfaces.is_empty());
        assert!(parsed.category.is_none());
    }
}
