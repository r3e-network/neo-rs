// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_raw_mem_pool.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{parse_number_or_string_token, parse_uint256_array_lossy, token_array};
use neo_primitives::UInt256;
use serde_json::{Map, Value};

/// Raw memory pool information matching C# `RpcRawMemPool`
#[derive(Debug, Clone)]
pub struct RpcRawMemPool {
    /// Current block height
    pub height: u32,

    /// List of verified transaction hashes
    pub verified: Vec<UInt256>,

    /// List of unverified transaction hashes
    pub unverified: Vec<UInt256>,
}

impl RpcRawMemPool {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "height".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.height)),
        );

        json.insert(
            "verified".to_string(),
            token_array(&self.verified, |hash| Value::String(hash.to_string())),
        );

        json.insert(
            "unverified".to_string(),
            token_array(&self.unverified, |hash| Value::String(hash.to_string())),
        );

        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let height_token = json
                .get("height")
                .ok_or("Missing or invalid 'height' field")?;
            let height = parse_number_or_string_token(
                height_token,
                "height",
                "Missing or invalid 'height' field",
                |value| value as u32,
            )?;

            let verified = parse_uint256_array_lossy(json, "verified");
            let unverified = parse_uint256_array_lossy(json, "unverified");

            Ok(Self {
                height,
                verified,
                unverified,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(
    RpcRawMemPool,
    RpcRawMemPool::to_json,
    RpcRawMemPool::from_json
);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;

    #[test]
    fn raw_mempool_roundtrip() {
        let pool = RpcRawMemPool {
            height: 10,
            verified: vec![UInt256::zero()],
            unverified: vec![UInt256::zero()],
        };
        let json = pool.to_json();
        let parsed = RpcRawMemPool::from_json(&json).unwrap();
        assert_eq!(parsed.height, pool.height);
        assert_eq!(parsed.verified.len(), 1);
        assert_eq!(parsed.unverified.len(), 1);
    }

    #[test]
    fn raw_mempool_accepts_numeric_height() {
        let mut json = Map::new();
        json.insert(
            "height".to_string(),
            neo_primitives::codec::json::number_value(5f64),
        );
        json.insert("verified".to_string(), Value::Array(Vec::new()));
        json.insert("unverified".to_string(), Value::Array(Vec::new()));

        let parsed = RpcRawMemPool::from_json(&json).unwrap();
        assert_eq!(parsed.height, 5);
    }

    #[test]
    fn raw_mempool_accepts_string_height() {
        let mut json = Map::new();
        json.insert("height".to_string(), Value::String("7".to_string()));
        json.insert("verified".to_string(), Value::Array(Vec::new()));
        json.insert("unverified".to_string(), Value::Array(Vec::new()));

        let parsed = RpcRawMemPool::from_json(&json).unwrap();
        assert_eq!(parsed.height, 7);
    }

    #[test]
    fn raw_mempool_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getrawmempoolbothasync") else {
            return;
        };
        let parsed = RpcRawMemPool::from_json(&expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn serde_accepts_string_height_via_wire_codec() {
        let hash = UInt256::zero();
        let raw = format!(r#"{{"height":"42","verified":["{hash}"],"unverified":[]}}"#);
        let parsed: RpcRawMemPool = serde_json::from_str(&raw).expect("deserialize");
        assert_eq!(parsed.height, 42);
        assert_eq!(parsed.verified, vec![hash]);
        assert!(parsed.unverified.is_empty());

        let roundtrip: RpcRawMemPool =
            serde_json::from_str(&serde_json::to_string(&parsed).expect("serialize"))
                .expect("roundtrip");
        assert_eq!(roundtrip.height, 42);
        assert_eq!(roundtrip.verified, vec![hash]);
    }
}
