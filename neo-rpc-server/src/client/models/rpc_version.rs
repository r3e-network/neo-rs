// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_version.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{object_array_from_iter, parse_string_array_lossy, token_array};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// RPC version information matching C# `RpcVersion`
///
/// Serde derives are the canonical serialization path; the hand-written
/// `to_json` / `from_json` methods are retained for backward compatibility and
/// C# wire parity (including the obsolete `network` field).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcVersion {
    /// TCP port
    #[serde(rename = "tcpport")]
    pub tcp_port: i32,

    /// Nonce
    pub nonce: u32,

    /// User agent string
    #[serde(rename = "useragent")]
    pub user_agent: String,

    /// WebSocket port; absent when the node does not serve WebSocket RPC
    #[serde(rename = "wsport", skip_serializing_if = "Option::is_none")]
    pub ws_port: Option<i32>,

    /// Protocol information
    pub protocol: RpcProtocol,

    /// RPC server settings (`rpc`); emitted by nodes since C# 3.6
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc: Option<RpcServerSettings>,
}

impl RpcVersion {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "network".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.protocol.network)),
        ); // Obsolete
        json.insert(
            "tcpport".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.tcp_port)),
        );
        json.insert(
            "nonce".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.nonce)),
        );
        json.insert(
            "useragent".to_string(),
            Value::String(self.user_agent.clone()),
        );
        if let Some(ws_port) = self.ws_port {
            json.insert(
                "wsport".to_string(),
                neo_primitives::codec::json::number_value(f64::from(ws_port)),
            );
        }
        if let Some(rpc) = &self.rpc {
            json.insert("rpc".to_string(), Value::Object(rpc.to_json()));
        }
        json.insert(
            "protocol".to_string(),
            Value::Object(self.protocol.to_json()),
        );
        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let tcp_port = json
                .get("tcpport")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'tcpport' field")? as i32;

            let nonce = json
                .get("nonce")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'nonce' field")? as u32;

            let user_agent = json
                .get("useragent")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'useragent' field")?;

            let protocol_json = json
                .get("protocol")
                .and_then(|v| v.as_object())
                .ok_or("Missing or invalid 'protocol' field")?;
            let protocol = RpcProtocol::from_json(protocol_json).map_err(|e| e.to_string())?;

            let ws_port = match json.get("wsport") {
                Some(Value::Number(number)) => number.as_f64().map(|v| v as i32),
                Some(Value::String(text)) => Some(
                    text.parse::<i32>()
                        .map_err(|_| format!("Invalid 'wsport' field: {text}"))?,
                ),
                _ => None,
            };
            let rpc = json
                .get("rpc")
                .and_then(|v| v.as_object())
                .map(|obj| RpcServerSettings::from_json(obj).map_err(|e| e.to_string()))
                .transpose()?;

            Ok(Self {
                tcp_port,
                nonce,
                user_agent,
                ws_port,
                protocol,
                rpc,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

/// RPC server settings reported by `getversion`, matching the C# `rpc` object
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcServerSettings {
    /// Maximum number of items an iterator session may return
    #[serde(rename = "maxiteratorresultitems")]
    pub max_iterator_result_items: u32,

    /// Whether iterator sessions are enabled on the node
    #[serde(rename = "sessionenabled")]
    pub session_enabled: bool,
}

impl RpcServerSettings {
    /// Converts to JSON
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "maxiteratorresultitems".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.max_iterator_result_items)),
        );
        json.insert(
            "sessionenabled".to_string(),
            Value::Bool(self.session_enabled),
        );
        json
    }

    /// Creates from JSON
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let max_iterator_result_items = json
                .get("maxiteratorresultitems")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'maxiteratorresultitems' field")?
                as u32;
            let session_enabled = neo_primitives::codec::json::as_csharp_boolean(
                json.get("sessionenabled")
                    .ok_or("Missing or invalid 'sessionenabled' field")?,
            );
            Ok(Self {
                max_iterator_result_items,
                session_enabled,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

/// RPC protocol information matching C# `RpcProtocol`
///
/// Serde derives use the wire field names; hand-written converters remain for
/// backward compatibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcProtocol {
    /// Network ID
    pub network: u32,

    /// Number of validators
    #[serde(rename = "validatorscount")]
    pub validators_count: i32,

    /// Milliseconds per block
    #[serde(rename = "msperblock")]
    pub milliseconds_per_block: u32,

    /// Max valid until block increment
    #[serde(rename = "maxvaliduntilblockincrement")]
    pub max_valid_until_block_increment: u32,

    /// Max traceable blocks
    #[serde(rename = "maxtraceableblocks")]
    pub max_traceable_blocks: u32,

    /// Address version
    #[serde(rename = "addressversion")]
    pub address_version: u8,

    /// Max transactions per block
    #[serde(rename = "maxtransactionsperblock")]
    pub max_transactions_per_block: u32,

    /// Memory pool max transactions
    #[serde(rename = "memorypoolmaxtransactions")]
    pub memory_pool_max_transactions: i32,

    /// Initial gas distribution
    #[serde(rename = "initialgasdistribution")]
    pub initial_gas_distribution: i64,

    /// Hardforks (BTreeMap for deterministic JSON serialization order)
    #[serde(with = "hardforks_serde")]
    pub hardforks: BTreeMap<String, u32>,

    /// Seed list
    #[serde(rename = "seedlist")]
    pub seed_list: Vec<String>,

    /// Standby committee
    #[serde(rename = "standbycommittee")]
    pub standby_committee: Vec<String>,
}

impl RpcProtocol {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "network".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.network)),
        );
        json.insert(
            "validatorscount".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.validators_count)),
        );
        json.insert(
            "msperblock".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.milliseconds_per_block)),
        );
        json.insert(
            "maxvaliduntilblockincrement".to_string(),
            neo_primitives::codec::json::number_value(f64::from(
                self.max_valid_until_block_increment,
            )),
        );
        json.insert(
            "maxtraceableblocks".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.max_traceable_blocks)),
        );
        json.insert(
            "addressversion".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.address_version)),
        );
        json.insert(
            "maxtransactionsperblock".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.max_transactions_per_block)),
        );
        json.insert(
            "memorypoolmaxtransactions".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.memory_pool_max_transactions)),
        );
        json.insert(
            "initialgasdistribution".to_string(),
            // Server serializes initial_gas_distribution as i64 via serde_json::json!().
            // The cast to f64 is exact for all known Neo values (≤ 5_200_000_000_000_000
            // ≈ 5.2×10¹⁵ < 2⁵³), so no precision is lost.
            neo_primitives::codec::json::number_value(self.initial_gas_distribution as f64),
        );

        json.insert(
            "hardforks".to_string(),
            object_array_from_iter(self.hardforks.iter().map(|(name, height)| {
                let mut obj = Map::new();
                obj.insert("name".to_string(), Value::String(name.clone()));
                obj.insert(
                    "blockheight".to_string(),
                    neo_primitives::codec::json::number_value(f64::from(*height)),
                );
                obj
            })),
        );

        json.insert(
            "standbycommittee".to_string(),
            token_array(&self.standby_committee, |member| {
                Value::String(member.clone())
            }),
        );

        json.insert(
            "seedlist".to_string(),
            token_array(&self.seed_list, |seed| Value::String(seed.clone())),
        );

        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let network = json
                .get("network")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'network' field")? as u32;

            let validators_count =
                json.get("validatorscount")
                    .and_then(neo_primitives::codec::json::as_csharp_number)
                    .ok_or("Missing or invalid 'validatorscount' field")? as i32;

            let milliseconds_per_block =
                json.get("msperblock")
                    .and_then(neo_primitives::codec::json::as_csharp_number)
                    .ok_or("Missing or invalid 'msperblock' field")? as u32;

            let max_valid_until_block_increment = json
                .get("maxvaliduntilblockincrement")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'maxvaliduntilblockincrement' field")?
                as u32;

            let max_traceable_blocks =
                json.get("maxtraceableblocks")
                    .and_then(neo_primitives::codec::json::as_csharp_number)
                    .ok_or("Missing or invalid 'maxtraceableblocks' field")? as u32;

            let address_version =
                json.get("addressversion")
                    .and_then(neo_primitives::codec::json::as_csharp_number)
                    .ok_or("Missing or invalid 'addressversion' field")? as u8;

            let max_transactions_per_block = json
                .get("maxtransactionsperblock")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'maxtransactionsperblock' field")?
                as u32;

            let memory_pool_max_transactions = json
                .get("memorypoolmaxtransactions")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'memorypoolmaxtransactions' field")?
                as i32;

            let initial_gas_distribution = json
                .get("initialgasdistribution")
                .and_then(neo_primitives::codec::json::as_csharp_number)
                .ok_or("Missing or invalid 'initialgasdistribution' field")?
                as i64;

            // Parse hardforks
            let hardforks = json
                .get("hardforks")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter(|item| !item.is_null())
                        .filter_map(|token| token.as_object())
                        .filter_map(|obj| {
                            let name = obj.get("name")?.as_str().map(str::to_owned)?;
                            let block_height = obj.get("blockheight")?.as_f64()? as u32;
                            Some((name, block_height))
                        })
                        .collect::<BTreeMap<_, _>>()
                })
                .unwrap_or_default();

            // Parse seed list
            let seed_list = parse_string_array_lossy(json, "seedlist");

            // Parse standby committee
            let standby_committee = parse_string_array_lossy(json, "standbycommittee");

            Ok(Self {
                network,
                validators_count,
                milliseconds_per_block,
                max_valid_until_block_increment,
                max_traceable_blocks,
                address_version,
                max_transactions_per_block,
                memory_pool_max_transactions,
                initial_gas_distribution,
                hardforks,
                seed_list,
                standby_committee,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;

    fn sample_protocol() -> RpcProtocol {
        let mut hardforks = BTreeMap::new();
        hardforks.insert("neo3".to_string(), 0);

        RpcProtocol {
            network: 5195086,
            validators_count: 7,
            milliseconds_per_block: 15_000,
            max_valid_until_block_increment: 10,
            max_traceable_blocks: 100_000,
            address_version: 53,
            max_transactions_per_block: 512,
            memory_pool_max_transactions: 50_000,
            initial_gas_distribution: 5_200_000_000_000_000,
            hardforks,
            seed_list: vec!["seed1".into(), "seed2".into()],
            standby_committee: vec!["comm1".into(), "comm2".into()],
        }
    }

    #[test]
    fn rpc_version_roundtrip() {
        let version = RpcVersion {
            tcp_port: 10333,
            nonce: 42,
            user_agent: "/NEO:3.6/".into(),
            ws_port: Some(10334),
            protocol: sample_protocol(),
            rpc: Some(RpcServerSettings {
                max_iterator_result_items: 100,
                session_enabled: true,
            }),
        };

        let json = version.to_json();
        let parsed = RpcVersion::from_json(&json).expect("version");

        assert_eq!(parsed.tcp_port, version.tcp_port);
        assert_eq!(parsed.nonce, version.nonce);
        assert_eq!(parsed.user_agent, version.user_agent);
        assert_eq!(parsed.protocol.network, version.protocol.network);
        assert_eq!(
            parsed.protocol.hardforks.get("neo3"),
            version.protocol.hardforks.get("neo3")
        );
        assert_eq!(parsed.protocol.seed_list.len(), 2);
        assert_eq!(parsed.protocol.standby_committee.len(), 2);
        assert_eq!(parsed.ws_port, Some(10334));
        assert_eq!(
            parsed.rpc.as_ref().map(|rpc| rpc.max_iterator_result_items),
            Some(100)
        );
        assert!(parsed.rpc.is_some_and(|rpc| rpc.session_enabled));
    }

    #[test]
    fn version_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getversionasync") else {
            return;
        };
        let parsed = RpcVersion::from_json(&expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn rpc_protocol_serde_uses_csharp_hardforks_array_and_accepts_legacy_map() {
        let protocol = sample_protocol();
        let serialized = serde_json::to_value(&protocol).expect("serialize RpcProtocol");
        assert_eq!(
            serialized["hardforks"],
            serde_json::json!([{"name": "neo3", "blockheight": 0}])
        );

        let roundtrip: RpcProtocol =
            serde_json::from_value(serialized).expect("deserialize array hardforks");
        assert_eq!(roundtrip.hardforks, protocol.hardforks);

        let mut legacy = serde_json::to_value(&protocol).expect("serialize template");
        legacy["hardforks"] = serde_json::json!({"neo3": 0, "Aspidochelone": 1730000});
        let from_map: RpcProtocol =
            serde_json::from_value(legacy).expect("deserialize legacy map hardforks");
        assert_eq!(from_map.hardforks.get("neo3"), Some(&0));
        assert_eq!(from_map.hardforks.get("Aspidochelone"), Some(&1_730_000));
    }
}

mod hardforks_serde {
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    #[derive(Serialize, Deserialize)]
    struct HardforkEntry {
        name: String,
        blockheight: u32,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum HardforksWire {
        Array(Vec<HardforkEntry>),
        Map(BTreeMap<String, u32>),
    }

    pub(super) fn serialize<S>(
        hardforks: &BTreeMap<String, u32>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(hardforks.len()))?;
        for (name, &blockheight) in hardforks {
            seq.serialize_element(&HardforkEntry {
                name: name.clone(),
                blockheight,
            })?;
        }
        seq.end()
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<BTreeMap<String, u32>, D::Error>
    where
        D: Deserializer<'de>,
    {
        match HardforksWire::deserialize(deserializer)? {
            HardforksWire::Array(entries) => Ok(entries
                .into_iter()
                .map(|entry| (entry.name, entry.blockheight))
                .collect()),
            HardforksWire::Map(map) => Ok(map),
        }
    }
}
