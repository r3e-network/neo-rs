// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_network_fee.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying LICENSE file in the main directory or
// http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.
use serde_json::{Map, Value};

/// Network fee reported by `calculatenetworkfee`, matching the C#
/// `RpcNetworkFee` result.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RpcNetworkFee {
    /// Network fee in GAS units
    pub network_fee: i64,
}

impl RpcNetworkFee {
    /// Converts to JSON
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "networkfee".to_string(),
            neo_primitives::codec::json::number_value(self.network_fee as f64),
        );
        json
    }

    /// Creates from JSON
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let network_fee = match json.get("networkfee") {
                Some(Value::Number(number)) => number
                    .as_i64()
                    .or_else(|| number.as_f64().map(|v| v as i64))
                    .ok_or_else(|| "Missing or invalid 'networkfee' field".to_string())?,
                Some(Value::String(text)) => text
                    .parse::<i64>()
                    .map_err(|_| format!("Invalid 'networkfee' field: {text}"))?,
                _ => return Err("Missing or invalid 'networkfee' field".to_string()),
            };

            Ok(Self { network_fee })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(
    RpcNetworkFee,
    RpcNetworkFee::to_json,
    RpcNetworkFee::from_json
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_network_fee_roundtrip() {
        let fee = RpcNetworkFee {
            network_fee: 123_456,
        };
        let json = fee.to_json();
        let parsed = RpcNetworkFee::from_json(&json).expect("network fee");
        assert_eq!(parsed, fee);
    }

    #[test]
    fn rpc_network_fee_reads_a_numeric_string() {
        let mut json = Map::new();
        json.insert(
            "networkfee".to_string(),
            Value::String("984060".to_string()),
        );
        let parsed = RpcNetworkFee::from_json(&json).expect("network fee");
        assert_eq!(parsed.network_fee, 984_060);
    }

    #[test]
    fn rpc_network_fee_rejects_a_missing_fee() {
        assert!(RpcNetworkFee::from_json(&Map::new()).is_err());
    }

    /// The serde form and the wire codec describe the same object.
    #[test]
    fn rpc_network_fee_serde_matches_the_wire_codec() {
        let fee = RpcNetworkFee {
            network_fee: 984_060,
        };
        let rendered = serde_json::to_value(&fee).expect("serialize");
        assert_eq!(
            rendered,
            serde_json::to_value(Value::Object(fee.to_json())).expect("wire json")
        );
        let parsed: RpcNetworkFee = serde_json::from_value(rendered).expect("deserialize");
        assert_eq!(parsed, fee);
    }
}
