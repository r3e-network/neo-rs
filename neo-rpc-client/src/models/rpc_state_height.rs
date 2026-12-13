// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_state_height.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying LICENSE file in the main directory or
// http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use neo_json::{JObject, JToken};
use serde::{Deserialize, Serialize};

/// State height reported by the state service method `getstateheight`, matching
/// the C# `GetStateHeight` result.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RpcStateHeight {
    /// Latest state root index stored locally, or `None` before genesis root persistence.
    #[serde(rename = "localrootindex")]
    pub local_root_index: Option<u32>,

    /// Latest state root index validated by this node, or `None` before any validated root.
    #[serde(rename = "validatedrootindex")]
    pub validated_root_index: Option<u32>,
}

impl RpcStateHeight {
    /// Converts to JSON
    #[must_use]
    pub fn to_json(&self) -> JObject {
        let mut json = JObject::new();
        json.insert(
            "localrootindex".to_string(),
            self.local_root_index
                .map_or(JToken::Null, |idx| JToken::Number(f64::from(idx))),
        );
        json.insert(
            "validatedrootindex".to_string(),
            self.validated_root_index
                .map_or(JToken::Null, |idx| JToken::Number(f64::from(idx))),
        );
        json
    }

    /// Creates from JSON
    pub fn from_json(json: &JObject) -> Result<Self, String> {
        let local_root_index = match json.get("localrootindex") {
            None => return Err("Missing 'localrootindex' field".to_string()),
            Some(JToken::Null) => None,
            Some(token) => Some(
                token
                    .as_number()
                    .ok_or("Missing or invalid 'localrootindex' field")? as u32,
            ),
        };
        let validated_root_index = match json.get("validatedrootindex") {
            None => return Err("Missing 'validatedrootindex' field".to_string()),
            Some(JToken::Null) => None,
            Some(token) => Some(
                token
                    .as_number()
                    .ok_or("Missing or invalid 'validatedrootindex' field")? as u32,
            ),
        };

        Ok(Self {
            local_root_index,
            validated_root_index,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_state_height_roundtrip() {
        let height = RpcStateHeight {
            local_root_index: Some(120),
            validated_root_index: Some(119),
        };
        let json = height.to_json();
        let parsed = RpcStateHeight::from_json(&json).expect("state height");
        assert_eq!(parsed, height);
    }

    #[test]
    fn rpc_state_height_roundtrips_null_indexes() {
        let height = RpcStateHeight {
            local_root_index: Some(0),
            validated_root_index: None,
        };
        let json = height.to_json();
        assert_eq!(json.get("validatedrootindex"), Some(&JToken::Null));
        let parsed = RpcStateHeight::from_json(&json).expect("state height with null");
        assert_eq!(parsed, height);
    }

    #[test]
    fn rpc_state_height_requires_both_indexes() {
        let mut json = JObject::new();
        json.insert("localrootindex".to_string(), JToken::Number(120f64));
        assert!(RpcStateHeight::from_json(&json).is_err());
    }

    /// The serde form and the wire codec describe the same object.
    #[test]
    fn rpc_state_height_serde_matches_the_wire_codec() {
        let height = RpcStateHeight {
            local_root_index: Some(10),
            validated_root_index: Some(9),
        };
        let rendered = serde_json::to_value(&height).expect("serialize");
        assert_eq!(
            rendered,
            serde_json::to_value(JToken::Object(height.to_json())).expect("wire json")
        );
        let parsed: RpcStateHeight = serde_json::from_value(rendered).expect("deserialize");
        assert_eq!(parsed, height);

        let null_height = RpcStateHeight {
            local_root_index: None,
            validated_root_index: None,
        };
        let rendered_null = serde_json::to_value(&null_height).expect("serialize null");
        assert_eq!(
            rendered_null,
            serde_json::to_value(JToken::Object(null_height.to_json())).expect("wire null json")
        );
        let parsed_null: RpcStateHeight = serde_json::from_value(rendered_null).expect("null");
        assert_eq!(parsed_null, null_height);
    }
}
