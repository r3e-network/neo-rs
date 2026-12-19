// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_found_states.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{base64_string_token, object_array, optional_base64_field_lossy};
use serde_json::{Map, Value};

/// Found states result matching C# `RpcFoundStates`
#[derive(Debug, Clone)]
pub struct RpcFoundStates {
    /// Whether results were truncated
    pub truncated: bool,

    /// Key-value pairs found
    pub results: Vec<(Vec<u8>, Vec<u8>)>,

    /// First proof
    pub first_proof: Option<Vec<u8>>,

    /// Last proof
    pub last_proof: Option<Vec<u8>>,
}

impl RpcFoundStates {
    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let truncated = json
                .get("truncated")
                .map(neo_primitives::codec::json::as_csharp_boolean)
                .ok_or("Missing or invalid 'truncated' field")?;

            let results = json
                .get("results")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter(|item| !item.is_null())
                        .filter_map(|token| token.as_object())
                        .filter_map(|obj| {
                            let key = optional_base64_field_lossy(obj, "key")?;
                            let value = optional_base64_field_lossy(obj, "value")?;
                            Some((key, value))
                        })
                        .collect()
                })
                .unwrap_or_default();

            let first_proof = optional_base64_field_lossy(json, "firstProof");
            let last_proof = optional_base64_field_lossy(json, "lastProof");

            Ok(Self {
                truncated,
                results,
                first_proof,
                last_proof,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }

    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("truncated".to_string(), Value::Bool(self.truncated));

        json.insert(
            "results".to_string(),
            object_array(&self.results, |(key, value)| {
                let mut entry = Map::new();
                entry.insert("key".to_string(), base64_string_token(key));
                entry.insert("value".to_string(), base64_string_token(value));
                entry
            }),
        );

        if let Some(first) = &self.first_proof {
            json.insert("firstProof".to_string(), base64_string_token(first));
        }
        if let Some(last) = &self.last_proof {
            json.insert("lastProof".to_string(), base64_string_token(last));
        }

        json
    }
}

wire_serde!(
    RpcFoundStates,
    RpcFoundStates::to_json,
    RpcFoundStates::from_json
);

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose};

    #[test]
    fn rpc_found_states_parses_results_and_proofs() {
        let mut json = Map::new();
        json.insert("truncated".to_string(), Value::Bool(true));

        let mut entry = Map::new();
        entry.insert(
            "key".to_string(),
            Value::String(general_purpose::STANDARD.encode(b"k")),
        );
        entry.insert(
            "value".to_string(),
            Value::String(general_purpose::STANDARD.encode(b"v")),
        );
        json.insert(
            "results".to_string(),
            Value::Array(vec![Value::Object(entry)]),
        );
        json.insert(
            "firstProof".to_string(),
            Value::String(general_purpose::STANDARD.encode(b"first")),
        );
        json.insert(
            "lastProof".to_string(),
            Value::String(general_purpose::STANDARD.encode(b"last")),
        );

        let parsed = RpcFoundStates::from_json(&json).expect("found states");
        assert!(parsed.truncated);
        assert_eq!(parsed.results.len(), 1);
        assert_eq!(parsed.results[0].0, b"k");
        assert_eq!(parsed.results[0].1, b"v");
        assert_eq!(parsed.first_proof.unwrap(), b"first");
        assert_eq!(parsed.last_proof.unwrap(), b"last");
    }

    #[test]
    fn rpc_found_states_roundtrip() {
        let found = RpcFoundStates {
            truncated: false,
            results: vec![(b"a".to_vec(), b"b".to_vec())],
            first_proof: None,
            last_proof: Some(b"tail".to_vec()),
        };
        let json = found.to_json();
        let parsed = RpcFoundStates::from_json(&json).expect("found states");
        assert_eq!(parsed.results.len(), 1);
        assert_eq!(parsed.last_proof.unwrap(), b"tail");
        // Ensure base64 encoding was applied
        let results = json
            .get("results")
            .and_then(|v| v.as_array())
            .expect("results array");
        let first = results.first().unwrap();
        let obj = first.as_object().unwrap();
        assert_eq!(
            obj.get("key")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .unwrap(),
            general_purpose::STANDARD.encode(b"a")
        );
    }

    #[test]
    fn rpc_found_states_keeps_lossy_base64_parse_behavior() {
        let mut valid = Map::new();
        valid.insert(
            "key".to_string(),
            Value::String(general_purpose::STANDARD.encode(b"k")),
        );
        valid.insert(
            "value".to_string(),
            Value::String(general_purpose::STANDARD.encode(b"v")),
        );

        let mut invalid_key = Map::new();
        invalid_key.insert("key".to_string(), Value::String("not base64".to_string()));
        invalid_key.insert(
            "value".to_string(),
            Value::String(general_purpose::STANDARD.encode(b"v")),
        );

        let mut invalid_value = Map::new();
        invalid_value.insert(
            "key".to_string(),
            Value::String(general_purpose::STANDARD.encode(b"k")),
        );
        invalid_value.insert("value".to_string(), Value::String("not base64".to_string()));

        let results = vec![
            Value::Object(valid),
            Value::Object(invalid_key),
            Value::Object(invalid_value),
            Value::String("not an object".to_string()),
            Value::Null,
        ];

        let mut json = Map::new();
        json.insert("truncated".to_string(), Value::Bool(false));
        json.insert("results".to_string(), Value::Array(results));
        json.insert(
            "firstProof".to_string(),
            Value::String("not base64".to_string()),
        );
        json.insert(
            "lastProof".to_string(),
            neo_primitives::codec::json::number_value(1.0),
        );

        let parsed = RpcFoundStates::from_json(&json).expect("lossy found states");
        assert_eq!(parsed.results, vec![(b"k".to_vec(), b"v".to_vec())]);
        assert_eq!(parsed.first_proof, None);
        assert_eq!(parsed.last_proof, None);
    }

    #[test]
    fn rpc_found_states_keeps_truncated_truthy_coercion() {
        let mut truthy = Map::new();
        truthy.insert("truncated".to_string(), Value::String("yes".to_string()));
        assert!(
            RpcFoundStates::from_json(&truthy)
                .expect("truthy truncated")
                .truncated
        );

        let mut falsy = Map::new();
        falsy.insert(
            "truncated".to_string(),
            neo_primitives::codec::json::number_value(0.0),
        );
        assert!(
            !RpcFoundStates::from_json(&falsy)
                .expect("falsy truncated")
                .truncated
        );
    }
}
