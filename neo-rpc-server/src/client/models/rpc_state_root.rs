// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_state_root.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.
use neo_primitives::UInt256;
use neo_protocol::witness::Witness;
use serde_json::{Map, Value};

/// State root information matching C# `RpcStateRoot`
#[derive(Debug, Clone)]
pub struct RpcStateRoot {
    /// Version
    pub version: u8,

    /// Index
    pub index: u32,

    /// Root hash
    pub root_hash: UInt256,

    /// Witness
    pub witness: Option<Witness>,
}

impl RpcStateRoot {
    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let version = json
                .get("version")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'version' field")? as u8;

            let index = json
                .get("index")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'index' field")? as u32;

            let root_hash = json
                .get("roothash")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .and_then(|s| UInt256::parse(&s).ok())
                .ok_or("Missing or invalid 'roothash' field")?;

            let witness = json
                .get("witnesses")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|token| token.as_object())
                .and_then(|obj| super::super::utility::witness_from_json(obj).ok());

            Ok(Self {
                version,
                index,
                root_hash,
                witness,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }

    /// Converts to JSON
    /// Matches C# `ToJson`
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "version".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.version)),
        );
        json.insert(
            "index".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.index)),
        );
        json.insert(
            "roothash".to_string(),
            Value::String(self.root_hash.to_string()),
        );

        let witnesses = match &self.witness {
            Some(witness) => {
                let witness_json = super::super::utility::witness_to_json(witness);
                vec![Value::Object(witness_json)]
            }
            None => Vec::new(),
        };
        json.insert("witnesses".to_string(), Value::Array(witnesses));

        json
    }
}

wire_serde!(RpcStateRoot, RpcStateRoot::to_json, RpcStateRoot::from_json);

#[cfg(test)]
mod tests {
    use super::*;
    use neo_cryptography::Base64;

    #[test]
    fn rpc_state_root_parses_with_witness() {
        let mut json = Map::new();
        json.insert(
            "version".to_string(),
            neo_primitives::codec::json::number_value(0f64),
        );
        json.insert(
            "index".to_string(),
            neo_primitives::codec::json::number_value(1f64),
        );
        json.insert(
            "roothash".to_string(),
            Value::String(UInt256::zero().to_string()),
        );

        let mut witness_obj = Map::new();
        witness_obj.insert(
            "invocation".to_string(),
            Value::String(Base64::encode(b"i")),
        );
        witness_obj.insert(
            "verification".to_string(),
            Value::String(Base64::encode(b"v")),
        );
        json.insert(
            "witnesses".to_string(),
            Value::Array(vec![Value::Object(witness_obj)]),
        );

        let parsed = RpcStateRoot::from_json(&json).expect("state root");
        assert_eq!(parsed.version, 0);
        assert_eq!(parsed.index, 1);
        assert_eq!(parsed.root_hash, UInt256::zero());
        let witness = parsed.witness.expect("witness");
        assert_eq!(witness.invocation_script(), b"i");
        assert_eq!(witness.verification_script(), b"v");
    }

    #[test]
    fn rpc_state_root_allows_missing_witness() {
        let mut json = Map::new();
        json.insert(
            "version".to_string(),
            neo_primitives::codec::json::number_value(0f64),
        );
        json.insert(
            "index".to_string(),
            neo_primitives::codec::json::number_value(1f64),
        );
        json.insert(
            "roothash".to_string(),
            Value::String(UInt256::zero().to_string()),
        );

        let parsed = RpcStateRoot::from_json(&json).expect("state root");
        assert!(parsed.witness.is_none());
    }

    #[test]
    fn rpc_state_root_roundtrip() {
        let root = RpcStateRoot {
            version: 1,
            index: 10,
            root_hash: UInt256::zero(),
            witness: None,
        };
        let json = root.to_json();
        assert_eq!(
            json.get("witnesses")
                .and_then(Value::as_array)
                .map(Vec::<Value>::len),
            Some(0)
        );
        let parsed = RpcStateRoot::from_json(&json).expect("state root");
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.index, 10);
    }

    #[test]
    fn rpc_state_root_roundtrip_with_witness_json() {
        let witness = super::super::super::utility::witness_from_json(&{
            let mut obj = Map::new();
            obj.insert(
                "invocation".to_string(),
                Value::String(Base64::encode(b"i")),
            );
            obj.insert(
                "verification".to_string(),
                Value::String(Base64::encode(b"v")),
            );
            obj
        })
        .unwrap();

        let root = RpcStateRoot {
            version: 2,
            index: 11,
            root_hash: UInt256::zero(),
            witness: Some(witness),
        };
        let json = root.to_json();
        assert_eq!(
            json.get("witnesses")
                .and_then(Value::as_array)
                .map(Vec::<Value>::len),
            Some(1)
        );
        let parsed = RpcStateRoot::from_json(&json).expect("state root");
        assert!(parsed.witness.is_some());
        let parsed_witness = parsed.witness.unwrap();
        assert_eq!(parsed_witness.invocation_script(), b"i");
        assert_eq!(parsed_witness.verification_script(), b"v");
    }
}
