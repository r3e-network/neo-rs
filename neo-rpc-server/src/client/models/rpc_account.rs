// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_account.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::insert_optional_string;
use serde_json::{Map, Value};

/// Account information matching C# `RpcAccount`
#[derive(Debug, Clone)]
pub struct RpcAccount {
    /// Account address
    pub address: String,

    /// Whether the account has a key
    pub has_key: bool,

    /// Account label
    pub label: Option<String>,

    /// Whether this is a watch-only account
    pub watch_only: bool,
}

impl RpcAccount {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("address".to_string(), Value::String(self.address.clone()));
        json.insert("haskey".to_string(), Value::Bool(self.has_key));
        insert_optional_string(&mut json, "label", self.label.as_deref());
        json.insert("watchonly".to_string(), Value::Bool(self.watch_only));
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

            let has_key = json
                .get("haskey")
                .map(neo_primitives::codec::json::as_csharp_boolean)
                .ok_or("Missing or invalid 'haskey' field")?;

            let label = json
                .get("label")
                .and_then(neo_primitives::codec::json::as_csharp_string);

            let watch_only = json
                .get("watchonly")
                .map(neo_primitives::codec::json::as_csharp_boolean)
                .ok_or("Missing or invalid 'watchonly' field")?;

            Ok(Self {
                address,
                has_key,
                label,
                watch_only,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(RpcAccount, RpcAccount::to_json, RpcAccount::from_json);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;

    #[test]
    fn rpc_account_roundtrip_with_label() {
        let account = RpcAccount {
            address: "NQ7cbaBqX1p5quJDQr6b1qnBZBHae3mJzA".to_string(),
            has_key: true,
            label: Some("main".to_string()),
            watch_only: false,
        };

        let json = account.to_json();
        let parsed = RpcAccount::from_json(&json).expect("account");
        assert_eq!(parsed.address, account.address);
        assert_eq!(parsed.has_key, account.has_key);
        assert_eq!(parsed.label, account.label);
        assert_eq!(parsed.watch_only, account.watch_only);
    }

    #[test]
    fn rpc_account_roundtrip_without_label() {
        let account = RpcAccount {
            address: "NQ7cbaBqX1p5quJDQr6b1qnBZBHae3mJzA".to_string(),
            has_key: false,
            label: None,
            watch_only: true,
        };

        let json = account.to_json();
        assert!(matches!(json.get("label"), Some(Value::Null)));
        let parsed = RpcAccount::from_json(&json).expect("account");
        assert!(parsed.label.is_none());
        assert!(parsed.watch_only);
    }

    #[test]
    fn account_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("importprivkeyasync") else {
            return;
        };
        let parsed = RpcAccount::from_json(&expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }
}
