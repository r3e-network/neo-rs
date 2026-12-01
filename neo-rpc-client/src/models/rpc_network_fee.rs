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

use neo_json::{JObject, JToken};
use serde::{Deserialize, Serialize};

/// Network fee reported by `calculatenetworkfee`, matching the C#
/// `RpcNetworkFee` result.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RpcNetworkFee {
    /// Network fee in GAS units
    #[serde(rename = "networkfee")]
    pub network_fee: i64,
}

impl RpcNetworkFee {
    /// Converts to JSON
    #[must_use]
    pub fn to_json(&self) -> JObject {
        let mut json = JObject::new();
        json.insert(
            "networkfee".to_string(),
            JToken::Number(self.network_fee as f64),
        );
        json
    }

    /// Creates from JSON
    pub fn from_json(json: &JObject) -> Result<Self, String> {
        let network_fee = match json.get("networkfee") {
            Some(JToken::Number(number)) => *number as i64,
            Some(JToken::String(text)) => text
                .parse::<i64>()
                .map_err(|_| format!("Invalid 'networkfee' field: {text}"))?,
            _ => return Err("Missing or invalid 'networkfee' field".to_string()),
        };

        Ok(Self { network_fee })
    }
}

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
        let mut json = JObject::new();
        json.insert(
            "networkfee".to_string(),
            JToken::String("984060".to_string()),
        );
        let parsed = RpcNetworkFee::from_json(&json).expect("network fee");
        assert_eq!(parsed.network_fee, 984_060);
    }

    #[test]
    fn rpc_network_fee_rejects_a_missing_fee() {
        assert!(RpcNetworkFee::from_json(&JObject::new()).is_err());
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
            serde_json::to_value(JToken::Object(fee.to_json())).expect("wire json")
        );
        let parsed: RpcNetworkFee = serde_json::from_value(rendered).expect("deserialize");
        assert_eq!(parsed, fee);
    }
}
