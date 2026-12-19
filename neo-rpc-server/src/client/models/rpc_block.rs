// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_block.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::insert_optional_string;
use neo_execution::ledger::Block;
use neo_primitives::UInt256;
use neo_protocol::ProtocolSettings;
use serde_json::{Map, Value};

/// RPC block information matching C# `RpcBlock`
#[derive(Debug, Clone)]
pub struct RpcBlock {
    /// The block data
    pub block: Block,

    /// Number of confirmations
    pub confirmations: u32,

    /// Hash of the next block
    pub next_block_hash: Option<UInt256>,
}

impl RpcBlock {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&mut self, protocol_settings: &ProtocolSettings) -> Map<String, Value> {
        let mut json = super::super::utility::block_to_json(&mut self.block, protocol_settings);
        json.insert(
            "confirmations".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.confirmations)),
        );

        insert_optional_string(
            &mut json,
            "nextblockhash",
            self.next_block_hash.as_ref().map(ToString::to_string),
        );
        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let block = super::super::utility::block_from_json(json, protocol_settings)
                .map_err(|e| e.to_string())?;

            let confirmations =
                json.get("confirmations")
                    .and_then(neo_primitives::codec::json::as_csharp_number)
                    .ok_or("Missing or invalid 'confirmations' field")? as u32;

            let next_block_hash = json
                .get("nextblockhash")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .and_then(|s| UInt256::parse(&s).ok());

            Ok(Self {
                block,
                confirmations,
                next_block_hash,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(
    RpcBlock,
    RpcBlock::to_json,
    RpcBlock::from_json,
    render_mut ProtocolSettings::default_settings()
);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;

    #[test]
    fn block_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getblockasync") else {
            return;
        };
        let settings = ProtocolSettings::default_settings();
        let mut parsed = RpcBlock::from_json(&expected, &settings).expect("parse");
        let actual = parsed.to_json(&settings);
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn block_serde_matches_wire_codec() {
        let mut block = RpcBlock {
            block: Block::new(),
            confirmations: 3,
            next_block_hash: Some(UInt256::from([0x11; 32])),
        };
        let wire = Value::Object(block.to_json(&ProtocolSettings::default_settings()));
        let via_serde = serde_json::to_value(&block).expect("serialize");
        assert_eq!(via_serde, serde_json::to_value(&wire).expect("wire value"));
        let decoded: RpcBlock = serde_json::from_value(via_serde).expect("deserialize");
        assert_eq!(decoded.confirmations, 3);
        assert_eq!(decoded.next_block_hash, Some(UInt256::from([0x11; 32])));
    }
}
