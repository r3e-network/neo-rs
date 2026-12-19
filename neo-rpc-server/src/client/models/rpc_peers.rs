// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_peers.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{
    object_array, parse_number_or_string_token, parse_optional_present_token_array_strict,
};
use serde_json::{Map, Value};

/// Peers information matching C# `RpcPeers`
#[derive(Debug, Clone)]
pub struct RpcPeers {
    /// Unconnected peers
    pub unconnected: Vec<RpcPeer>,

    /// Bad peers
    pub bad: Vec<RpcPeer>,

    /// Connected peers
    pub connected: Vec<RpcPeer>,
}

impl RpcPeers {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();

        json.insert(
            "unconnected".to_string(),
            object_array(&self.unconnected, RpcPeer::to_json),
        );

        json.insert("bad".to_string(), object_array(&self.bad, RpcPeer::to_json));

        json.insert(
            "connected".to_string(),
            object_array(&self.connected, RpcPeer::to_json),
        );

        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let unconnected = parse_peer_list(json, "unconnected")?;
            let bad = parse_peer_list(json, "bad")?;
            let connected = parse_peer_list(json, "connected")?;

            Ok(Self {
                unconnected,
                bad,
                connected,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

/// Individual peer information matching C# `RpcPeer`
#[derive(Debug, Clone)]
pub struct RpcPeer {
    /// Peer address
    pub address: String,

    /// Peer port
    pub port: i32,
}

impl RpcPeer {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("address".to_string(), Value::String(self.address.clone()));
        json.insert(
            "port".to_string(),
            neo_primitives::codec::json::number_value(f64::from(self.port)),
        );
        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let address = json
                .get("address")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'address' field")?;

            let port_token = json.get("port").ok_or("Missing or invalid 'port' field")?;
            let port = parse_number_or_string_token(
                port_token,
                "port",
                "Invalid 'port' field type",
                |value| value as i32,
            )?;

            Ok(Self { address, port })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(RpcPeers, RpcPeers::to_json, RpcPeers::from_json);
wire_serde!(RpcPeer, RpcPeer::to_json, RpcPeer::from_json);

fn parse_peer_list(json: &Map<String, Value>, field: &str) -> Result<Vec<RpcPeer>, String> {
    parse_optional_present_token_array_strict(json, field, |token| {
        token
            .as_object()
            .ok_or_else(|| format!("{field} entry must be an object"))
            .and_then(|obj| {
                RpcPeer::from_json(obj)
                    .map_err(|e| e.data().unwrap_or_else(|| e.message()).to_string())
            })
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;

    #[test]
    fn rpc_peer_roundtrip_accepts_numeric_port() {
        let peer = RpcPeer {
            address: "127.0.0.1".to_string(),
            port: 20333,
        };
        let json = peer.to_json();
        assert_eq!(
            json.get("port")
                .and_then(neo_primitives::codec::json::as_csharp_number),
            Some(20333.0)
        );

        let parsed = RpcPeer::from_json(&json).expect("peer");
        assert_eq!(parsed.address, peer.address);
        assert_eq!(parsed.port, peer.port);
    }

    #[test]
    fn rpc_peer_accepts_string_port() {
        let mut json = Map::new();
        json.insert("address".to_string(), Value::String("10.0.0.1".to_string()));
        json.insert("port".to_string(), Value::String("20334".to_string()));

        let parsed = RpcPeer::from_json(&json).expect("peer");
        assert_eq!(parsed.address, "10.0.0.1");
        assert_eq!(parsed.port, 20334);
    }

    #[test]
    fn rpc_peers_roundtrip() {
        let peers = RpcPeers {
            unconnected: vec![RpcPeer {
                address: "1.1.1.1".into(),
                port: 1,
            }],
            bad: vec![],
            connected: vec![RpcPeer {
                address: "2.2.2.2".into(),
                port: 2,
            }],
        };

        let json = peers.to_json();
        let parsed = RpcPeers::from_json(&json).expect("peers");

        assert_eq!(parsed.unconnected.len(), 1);
        assert_eq!(parsed.connected.len(), 1);
        assert_eq!(parsed.unconnected[0].address, "1.1.1.1");
        assert_eq!(parsed.connected[0].port, 2);
    }

    #[test]
    fn parse_peer_list_fails_on_bad_entry_type() {
        let mut json = Map::new();
        json.insert("connected".to_string(), Value::Bool(true));
        let parsed = RpcPeers::from_json(&json);
        assert!(parsed.is_ok(), "non-array defaults to empty peers list");

        let mut invalid = Map::new();
        invalid.insert("connected".to_string(), Value::Array(vec![Value::Null]));
        let parsed = RpcPeers::from_json(&invalid);
        assert!(parsed.is_err());

        let mut incomplete_peer = Map::new();
        incomplete_peer.insert(
            "address".to_string(),
            Value::String("127.0.0.1".to_string()),
        );
        invalid.insert(
            "connected".to_string(),
            Value::Array(vec![Value::Object(incomplete_peer)]),
        );
        let parsed = RpcPeers::from_json(&invalid);
        assert_eq!(
            parsed.expect_err("peer parse error propagates").data(),
            Some("Missing or invalid 'port' field")
        );
    }

    #[test]
    fn parse_peer_list_rejects_null_array_slots() {
        let mut peer = Map::new();
        peer.insert(
            "address".to_string(),
            Value::String("127.0.0.1".to_string()),
        );
        peer.insert(
            "port".to_string(),
            neo_primitives::codec::json::number_value(20333.0),
        );

        let connected = vec![Value::Null, Value::Object(peer)];

        let mut json = Map::new();
        json.insert("connected".to_string(), Value::Array(connected));

        assert!(RpcPeers::from_json(&json).is_err());
    }

    #[test]
    fn peers_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getpeersasync") else {
            return;
        };
        let parsed = RpcPeers::from_json(&expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn serde_accepts_wire_string_ports_and_omitted_lists() {
        let parsed: RpcPeers =
            serde_json::from_str(r#"{"connected":[{"address":"10.0.0.1","port":"20333"}]}"#)
                .expect("deserialize wire peers");
        assert!(parsed.unconnected.is_empty());
        assert!(parsed.bad.is_empty());
        assert_eq!(parsed.connected.len(), 1);
        assert_eq!(parsed.connected[0].port, 20333);

        let reencoded = serde_json::to_string(&parsed).expect("serialize");
        let roundtrip: RpcPeers = serde_json::from_str(&reencoded).expect("roundtrip");
        assert_eq!(roundtrip.connected[0].port, 20333);
    }
}
