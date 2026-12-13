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
use neo_json::{JObject, JToken};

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
    pub fn to_json(&self) -> JObject {
        let mut json = JObject::new();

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
    pub fn from_json(json: &JObject) -> Result<Self, String> {
        let unconnected = parse_peer_list(json, "unconnected")?;
        let bad = parse_peer_list(json, "bad")?;
        let connected = parse_peer_list(json, "connected")?;

        Ok(Self {
            unconnected,
            bad,
            connected,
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
    pub fn to_json(&self) -> JObject {
        let mut json = JObject::new();
        json.insert("address".to_string(), JToken::String(self.address.clone()));
        json.insert("port".to_string(), JToken::Number(f64::from(self.port)));
        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(json: &JObject) -> Result<Self, String> {
        let address = json
            .get("address")
            .and_then(neo_json::JToken::as_string)
            .ok_or("Missing or invalid 'address' field")?;

        let port_token = json.get("port").ok_or("Missing or invalid 'port' field")?;
        let port = parse_number_or_string_token(
            port_token,
            "port",
            "Invalid 'port' field type",
            |value| value as i32,
        )?;

        Ok(Self { address, port })
    }
}

wire_serde!(RpcPeers, RpcPeers::to_json, RpcPeers::from_json);
wire_serde!(RpcPeer, RpcPeer::to_json, RpcPeer::from_json);

fn parse_peer_list(json: &JObject, field: &str) -> Result<Vec<RpcPeer>, String> {
    parse_optional_present_token_array_strict(json, field, |token| {
        token
            .as_object()
            .ok_or_else(|| format!("{field} entry must be an object"))
            .and_then(RpcPeer::from_json)
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;
    use neo_json::{JArray, JToken};

    #[test]
    fn rpc_peer_roundtrip_accepts_numeric_port() {
        let peer = RpcPeer {
            address: "127.0.0.1".to_string(),
            port: 20333,
        };
        let json = peer.to_json();
        assert_eq!(
            json.get("port").and_then(neo_json::JToken::as_number),
            Some(20333.0)
        );

        let parsed = RpcPeer::from_json(&json).expect("peer");
        assert_eq!(parsed.address, peer.address);
        assert_eq!(parsed.port, peer.port);
    }

    #[test]
    fn rpc_peer_accepts_string_port() {
        let mut json = JObject::new();
        json.insert(
            "address".to_string(),
            JToken::String("10.0.0.1".to_string()),
        );
        json.insert("port".to_string(), JToken::String("20334".to_string()));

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
        let mut json = JObject::new();
        json.insert("connected".to_string(), JToken::Boolean(true));
        let parsed = RpcPeers::from_json(&json);
        assert!(parsed.is_ok(), "non-array defaults to empty peers list");

        let mut invalid = JObject::new();
        invalid.insert(
            "connected".to_string(),
            JToken::Array(JArray::from(vec![JToken::Null])),
        );
        let parsed = RpcPeers::from_json(&invalid);
        assert!(parsed.is_err());

        let mut incomplete_peer = JObject::new();
        incomplete_peer.insert(
            "address".to_string(),
            JToken::String("127.0.0.1".to_string()),
        );
        invalid.insert(
            "connected".to_string(),
            JToken::Array(JArray::from(vec![JToken::Object(incomplete_peer)])),
        );
        let parsed = RpcPeers::from_json(&invalid);
        assert_eq!(
            parsed.expect_err("peer parse error propagates"),
            "Missing or invalid 'port' field"
        );
    }

    #[test]
    fn parse_peer_list_skips_empty_array_slots() {
        let mut peer = JObject::new();
        peer.insert(
            "address".to_string(),
            JToken::String("127.0.0.1".to_string()),
        );
        peer.insert("port".to_string(), JToken::Number(20333.0));

        let mut connected = JArray::new();
        connected.add(None);
        connected.add(Some(JToken::Object(peer)));

        let mut json = JObject::new();
        json.insert("connected".to_string(), JToken::Array(connected));

        let parsed = RpcPeers::from_json(&json).expect("peers");
        assert_eq!(parsed.connected.len(), 1);
        assert_eq!(parsed.connected[0].address, "127.0.0.1");
    }

    #[test]
    fn peers_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getpeersasync") else {
            return;
        };
        let parsed = RpcPeers::from_json(&expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(expected.to_string(), actual.to_string());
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
