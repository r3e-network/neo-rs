// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_nef_file.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{object_array, parse_object_array_lossy};
use super::RpcMethodToken;
use neo_cryptography::Base64;
use neo_execution::contract_state::NefFile;
use serde_json::{Map, Value};

/// RPC NEF file helper matching C# `RpcNefFile`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcNefFile {
    /// The NEF file
    pub nef_file: NefFile,
}

impl RpcNefFile {
    /// Creates a new wrapper from a NEF file
    #[must_use]
    pub const fn new(nef_file: NefFile) -> Self {
        Self { nef_file }
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let compiler = json
                .get("compiler")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'compiler' field")?;

            let source = json
                .get("source")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'source' field")?;

            let tokens = parse_object_array_lossy(json, "tokens", |obj| {
                RpcMethodToken::from_json(obj).map_err(|e| e.to_string())
            });

            let script = json
                .get("script")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .and_then(|s| Base64::try_decode(s).ok())
                .ok_or("Missing or invalid 'script' field")?;

            let checksum = json
                .get("checksum")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'checksum' field")? as u32;

            Ok(Self {
                nef_file: NefFile {
                    compiler,
                    source,
                    tokens: tokens.into_iter().map(|t| t.method_token).collect(),
                    script,
                    checksum,
                },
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
            "magic".to_string(),
            neo_primitives::codec::json::number_value(f64::from(NefFile::MAGIC)),
        );
        json.insert(
            "compiler".to_string(),
            Value::String(self.nef_file.compiler.clone()),
        );
        json.insert(
            "source".to_string(),
            Value::String(self.nef_file.source.clone()),
        );
        json.insert(
            "tokens".to_string(),
            object_array(&self.nef_file.tokens, |t| {
                RpcMethodToken {
                    method_token: t.clone(),
                }
                .to_json()
            }),
        );
        json.insert(
            "script".to_string(),
            Value::String(Base64::encode(&self.nef_file.script)),
        );
        json.insert(
            "checksum".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.nef_file.checksum)),
        );
        json
    }
}

wire_serde!(RpcNefFile, RpcNefFile::to_json, RpcNefFile::from_json);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{assert_serde_wire_roundtrip, rpc_case_result};
    use super::*;
    use neo_execution::MethodToken;

    fn sample_nef() -> NefFile {
        NefFile {
            compiler: "neo".into(),
            source: "src".into(),
            tokens: vec![MethodToken::default()],
            script: vec![1, 2, 3],
            checksum: 999,
        }
    }

    #[test]
    fn rpc_nef_file_roundtrip() {
        let nef = sample_nef();
        let rpc = RpcNefFile::new(nef.clone());
        let json = rpc.to_json();
        let parsed = RpcNefFile::from_json(&json).expect("nef");
        assert_eq!(parsed.nef_file.compiler, nef.compiler);
        assert_eq!(parsed.nef_file.tokens.len(), nef.tokens.len());
        assert_eq!(parsed.nef_file.script, nef.script);
        assert_eq!(parsed.nef_file.checksum, nef.checksum);
    }

    #[test]
    fn rpc_nef_file_rejects_missing_script() {
        let mut json = Map::new();
        json.insert("compiler".to_string(), Value::String("neo".into()));
        json.insert("source".to_string(), Value::String("src".into()));
        json.insert("tokens".to_string(), Value::Array(Vec::new()));
        json.insert(
            "checksum".to_string(),
            neo_primitives::codec::json::number_value(1f64),
        );

        assert!(RpcNefFile::from_json(&json).is_err());
    }

    #[test]
    fn nef_to_json_matches_rpc_test_case() {
        let Some(result) = rpc_case_result("getcontractstateasync") else {
            return;
        };
        let expected = result
            .get("nef")
            .and_then(Value::as_object)
            .expect("nef result");
        let parsed = RpcNefFile::from_json(expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
        assert_serde_wire_roundtrip::<RpcNefFile>("nef", expected);
    }
}
