// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_block_header.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::RpcUtility;
use neo_primitives::UInt256;
use neo_primitives::codec::Serializable;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Header as BlockHeader;
use serde_json::{Map, Value};

/// RPC block header information matching C# `RpcBlockHeader`
#[derive(Debug, Clone)]
pub struct RpcBlockHeader {
    /// The block header data
    pub header: BlockHeader,

    /// Number of confirmations
    pub confirmations: u32,

    /// Hash of the next block
    pub next_block_hash: Option<UInt256>,
}

impl RpcBlockHeader {
    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let confirmations =
                json.get("confirmations")
                    .and_then(neo_primitives::codec::json::as_csharp_number)
                    .ok_or("Missing or invalid 'confirmations' field")? as u32;

            let next_block_hash = json
                .get("nextblockhash")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .and_then(|s| UInt256::parse(&s).ok());

            Ok(Self {
                header: RpcUtility::header_from_json(json, protocol_settings)
                    .map_err(|e| e.to_string())?,
                confirmations,
                next_block_hash,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }

    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&mut self, protocol_settings: &ProtocolSettings) -> Map<String, Value> {
        let header = &mut self.header;
        let mut json = Map::new();
        json.insert("hash".to_string(), Value::String(header.hash().to_string()));
        json.insert(
            "size".to_string(),
            neo_primitives::codec::json::number_value(header.size() as f64),
        );
        RpcUtility::insert_header_fields(&mut json, header, protocol_settings);
        json.insert(
            "confirmations".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.confirmations)),
        );
        if let Some(next_block_hash) = &self.next_block_hash {
            json.insert(
                "nextblockhash".to_string(),
                Value::String(next_block_hash.to_string()),
            );
        }
        json
    }
}

wire_serde!(
    RpcBlockHeader,
    RpcBlockHeader::to_json,
    RpcBlockHeader::from_json,
    render_mut ProtocolSettings::default_settings()
);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;
    use neo_cryptography::Base64;

    fn sample_witness_json(invocation: &[u8], verification: &[u8]) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert(
            "invocation".to_string(),
            Value::String(Base64::encode(invocation)),
        );
        obj.insert(
            "verification".to_string(),
            Value::String(Base64::encode(verification)),
        );
        obj
    }

    #[test]
    fn parses_block_header_from_json() {
        let mut json = Map::new();
        json.insert(
            "version".to_string(),
            neo_primitives::codec::json::number_value(0.0),
        );
        json.insert(
            "previousblockhash".to_string(),
            Value::String(UInt256::zero().to_string()),
        );
        json.insert(
            "merkleroot".to_string(),
            Value::String(UInt256::zero().to_string()),
        );
        json.insert(
            "time".to_string(),
            neo_primitives::codec::json::number_value(123.0),
        );
        json.insert(
            "nonce".to_string(),
            Value::String(format!("{:016x}", 42u64)),
        );
        json.insert(
            "index".to_string(),
            neo_primitives::codec::json::number_value(5.0),
        );
        json.insert(
            "primary".to_string(),
            neo_primitives::codec::json::number_value(3.0),
        );
        json.insert(
            "nextconsensus".to_string(),
            Value::String(neo_primitives::UInt160::zero().to_string()),
        );

        let witness_json = sample_witness_json(&[1, 2, 3], &[4, 5, 6]);
        json.insert(
            "witnesses".to_string(),
            Value::Array(vec![Value::Object(witness_json)]),
        );

        json.insert(
            "confirmations".to_string(),
            neo_primitives::codec::json::number_value(8.0),
        );
        json.insert(
            "nextblockhash".to_string(),
            Value::String(UInt256::zero().to_string()),
        );

        let settings = ProtocolSettings::default();
        let rpc_header = RpcBlockHeader::from_json(&json, &settings).expect("should parse");

        assert_eq!(rpc_header.header.version(), 0);
        assert_eq!(rpc_header.header.timestamp(), 123);
        assert_eq!(rpc_header.header.nonce(), 42);
        assert_eq!(rpc_header.confirmations, 8);
        assert!(rpc_header.next_block_hash.is_some());
        assert_eq!(rpc_header.header.witness.invocation_script(), &[1, 2, 3]);
        assert_eq!(rpc_header.header.witness.verification_script(), &[4, 5, 6]);
    }

    #[test]
    fn block_header_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getblockheaderasync") else {
            return;
        };
        let settings = ProtocolSettings::default_settings();
        let mut parsed = RpcBlockHeader::from_json(&expected, &settings).expect("parse");
        let actual = parsed.to_json(&settings);
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn block_header_serde_matches_wire_codec() {
        let mut hdr = RpcBlockHeader {
            header: BlockHeader::new(),
            confirmations: 5,
            next_block_hash: Some(UInt256::from([0x22; 32])),
        };
        let wire = Value::Object(hdr.to_json(&ProtocolSettings::default_settings()));
        let via_serde = serde_json::to_value(&hdr).expect("serialize");
        assert_eq!(via_serde, serde_json::to_value(&wire).expect("wire value"));
        let decoded: RpcBlockHeader = serde_json::from_value(via_serde).expect("deserialize");
        assert_eq!(decoded.confirmations, 5);
        assert_eq!(decoded.next_block_hash, Some(UInt256::from([0x22; 32])));
    }
}
