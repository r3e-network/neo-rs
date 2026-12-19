// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_validate_address_result.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.
use serde_json::{Map, Value};

/// Address validation result matching C# `RpcValidateAddressResult`
#[derive(Debug, Clone)]
pub struct RpcValidateAddressResult {
    /// The address that was validated
    pub address: String,

    /// Whether the address is valid
    pub is_valid: bool,
}

impl RpcValidateAddressResult {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert("address".to_string(), Value::String(self.address.clone()));
        json.insert("isvalid".to_string(), Value::Bool(self.is_valid));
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

            let is_valid = json
                .get("isvalid")
                .map(neo_primitives::codec::json::as_csharp_boolean)
                .ok_or("Missing or invalid 'isvalid' field")?;

            Ok(Self { address, is_valid })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(
    RpcValidateAddressResult,
    RpcValidateAddressResult::to_json,
    RpcValidateAddressResult::from_json
);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;

    #[test]
    fn validate_address_roundtrip() {
        let result = RpcValidateAddressResult {
            address: "addr".to_string(),
            is_valid: true,
        };
        let json = result.to_json();
        let parsed = RpcValidateAddressResult::from_json(&json).unwrap();
        assert_eq!(parsed.address, result.address);
        assert!(parsed.is_valid);
    }

    #[test]
    fn validate_address_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("validateaddressasync") else {
            return;
        };
        let parsed = RpcValidateAddressResult::from_json(&expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }
}
