// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_response.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// RPC response structure matching C# `RpcResponse`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    /// Response ID
    pub id: Value,

    /// JSON-RPC version
    #[serde(rename = "jsonrpc")]
    pub json_rpc: String,

    /// Error if present
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcResponseError>,

    /// Result if successful
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,

    /// Raw response string
    #[serde(skip)]
    pub raw_response: Option<String>,
}

impl RpcResponse {
    /// Creates an RPC response from JSON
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

            let result = json.get("result").cloned();

            let error = json
                .get("error")
                .and_then(|e| e.as_object())
                .and_then(|obj| RpcResponseError::from_json(obj).ok());

            Ok(Self {
                id,
                json_rpc,
                error,
                result,
                raw_response: None,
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

        let error = self
            .error
            .as_ref()
            .map_or(Value::Null, |value| Value::Object(value.to_json()));
        json.insert("error".to_string(), error);

        let result = self.result.clone().unwrap_or(Value::Null);
        json.insert("result".to_string(), result);

        json
    }
}

/// RPC response error structure matching C# `RpcResponseError`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponseError {
    /// Error code
    pub code: i32,

    /// Error message
    pub message: String,

    /// Additional error data
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcResponseError {
    /// Creates an RPC response error from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let code = json
                .get("code")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'code' field")? as i32;

            let message = json
                .get("message")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'message' field")?;

            let data = json.get("data").cloned();

            Ok(Self {
                code,
                message,
                data,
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
        json.insert(
            "code".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.code)),
        );
        json.insert("message".to_string(), Value::String(self.message.clone()));

        let data = self.data.clone().unwrap_or(Value::Null);
        json.insert("data".to_string(), data);

        json
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_response;
    use super::*;

    #[test]
    fn rpc_response_roundtrip_success() {
        let resp = RpcResponse {
            id: neo_primitives::codec::json::number_value(1f64),
            json_rpc: "2.0".to_string(),
            error: None,
            result: Some(Value::String("ok".to_string())),
            raw_response: None,
        };
        let json = resp.to_json();
        let parsed = RpcResponse::from_json(&json).unwrap();
        assert_eq!(parsed.json_rpc, resp.json_rpc);
        assert!(parsed.error.is_none());
        assert_eq!(
            parsed
                .result
                .as_ref()
                .unwrap()
                .as_str()
                .map(str::to_owned)
                .unwrap(),
            "ok"
        );
    }

    #[test]
    fn rpc_response_roundtrip_error() {
        let err = RpcResponseError {
            code: -1,
            message: "bad".to_string(),
            data: Some(Value::String("info".to_string())),
        };
        let mut json = Map::new();
        json.insert("id".to_string(), Value::Null);
        json.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        json.insert("error".to_string(), Value::Object(err.to_json()));

        let parsed = RpcResponse::from_json(&json).unwrap();
        let parsed_err = parsed.error.unwrap();
        assert_eq!(parsed_err.code, err.code);
        assert_eq!(parsed_err.message, err.message);
        assert_eq!(
            parsed_err
                .data
                .unwrap()
                .as_str()
                .map(str::to_owned)
                .unwrap(),
            "info"
        );
    }

    #[test]
    fn rpc_response_to_json_with_result_and_error_data() {
        let resp = RpcResponse {
            id: Value::String("1".into()),
            json_rpc: "2.0".into(),
            error: Some(RpcResponseError {
                code: -32000,
                message: "failure".into(),
                data: Some(Value::String("details".into())),
            }),
            result: Some(Value::String("ignored".into())),
            raw_response: None,
        };

        let json = resp.to_json();
        let parsed = RpcResponse::from_json(&json).unwrap();
        let err = parsed.error.unwrap();
        assert_eq!(err.code, -32000);
        assert_eq!(err.message, "failure");
        assert_eq!(
            err.data.unwrap().as_str().map(str::to_owned).unwrap(),
            "details"
        );
        assert_eq!(
            parsed.result.unwrap().as_str().map(str::to_owned).unwrap(),
            "ignored"
        );
    }

    fn build_expected_response(response: &Map<String, Value>) -> Map<String, Value> {
        let mut expected = Map::new();
        expected.insert(
            "id".to_string(),
            response.get("id").cloned().unwrap_or(Value::Null),
        );
        expected.insert(
            "jsonrpc".to_string(),
            response
                .get("jsonrpc")
                .cloned()
                .unwrap_or(Value::String("2.0".into())),
        );
        expected.insert(
            "error".to_string(),
            response.get("error").cloned().unwrap_or(Value::Null),
        );
        expected.insert(
            "result".to_string(),
            response.get("result").cloned().unwrap_or(Value::Null),
        );
        expected
    }

    #[test]
    fn response_to_json_matches_rpc_test_case_success() {
        let Some(response) = rpc_case_response("getbestblockhashasync") else {
            return;
        };
        let expected = build_expected_response(&response);
        let parsed = RpcResponse::from_json(&response).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn response_to_json_matches_rpc_test_case_error() {
        let Some(response) = rpc_case_response("sendrawtransactionasyncerror") else {
            return;
        };
        let expected = build_expected_response(&response);
        let parsed = RpcResponse::from_json(&response).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }
}
