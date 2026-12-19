// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_request.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::cloned_token_array;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// RPC request structure matching C# `RpcRequest`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    /// Request ID
    pub id: Value,

    /// JSON-RPC version
    #[serde(rename = "jsonrpc")]
    pub json_rpc: String,

    /// Method name
    pub method: String,

    /// Method parameters
    pub params: Vec<Value>,
}

impl RpcRequest {
    /// Creates a new RPC request
    #[must_use]
    pub fn new(id: Value, method: String, params: Vec<Value>) -> Self {
        Self {
            id,
            json_rpc: "2.0".to_string(),
            method,
            params,
        }
    }

    /// Creates an RPC request from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let id = json.get("id").ok_or("Missing 'id' field")?.clone();

            let json_rpc = json
                .get("jsonrpc")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'jsonrpc' field")?;

            let method = json
                .get("method")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'method' field")?;

            let params = json
                .get("params")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            Ok(Self {
                id,
                json_rpc,
                method,
                params,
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
        json.insert("id".to_string(), self.id.clone());
        json.insert("jsonrpc".to_string(), Value::String(self.json_rpc.clone()));
        json.insert("method".to_string(), Value::String(self.method.clone()));
        json.insert("params".to_string(), cloned_token_array(&self.params));
        json
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_request;
    use super::*;

    #[test]
    fn rpc_request_roundtrip() {
        let req = RpcRequest {
            id: neo_primitives::codec::json::number_value(7f64),
            json_rpc: "2.0".to_string(),
            method: "getblock".to_string(),
            params: vec![Value::String("0xabc".to_string())],
        };
        let json = req.to_json();
        let parsed = RpcRequest::from_json(&json).unwrap();
        assert_eq!(parsed.id.as_f64(), Some(7f64));
        assert_eq!(parsed.json_rpc, req.json_rpc);
        assert_eq!(parsed.method, req.method);
        assert_eq!(parsed.params.len(), 1);
    }

    #[test]
    fn rpc_request_defaults_params_and_accepts_string_id() {
        let mut json = Map::new();
        json.insert("id".to_string(), Value::String("abc".to_string()));
        json.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        json.insert(
            "method".to_string(),
            Value::String("getversion".to_string()),
        );

        let parsed = RpcRequest::from_json(&json).unwrap();
        assert_eq!(parsed.id.as_str().map(str::to_owned).unwrap(), "abc");
        assert!(parsed.params.is_empty());
    }

    fn build_expected_request(request: &Map<String, Value>) -> Map<String, Value> {
        let mut expected = Map::new();
        expected.insert(
            "id".to_string(),
            request.get("id").cloned().unwrap_or(Value::Null),
        );
        expected.insert(
            "jsonrpc".to_string(),
            request
                .get("jsonrpc")
                .cloned()
                .unwrap_or(Value::String("2.0".into())),
        );
        expected.insert(
            "method".to_string(),
            request
                .get("method")
                .cloned()
                .unwrap_or(Value::String(String::new())),
        );
        expected.insert(
            "params".to_string(),
            request
                .get("params")
                .cloned()
                .unwrap_or(Value::Array(Vec::new())),
        );
        expected
    }

    #[test]
    fn request_to_json_matches_rpc_test_case_with_params() {
        let Some(request) = rpc_case_request("sendrawtransactionasyncerror") else {
            return;
        };
        let expected = build_expected_request(&request);
        let parsed = RpcRequest::from_json(&request).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn request_to_json_matches_rpc_test_case_without_params() {
        let Some(request) = rpc_case_request("getbestblockhashasync") else {
            return;
        };
        let expected = build_expected_request(&request);
        let parsed = RpcRequest::from_json(&request).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }
}
