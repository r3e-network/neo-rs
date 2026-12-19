// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_validator.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::parse_number_or_string_token;
use num_bigint::BigInt;
use serde_json::{Map, Value};

/// Validator information matching C# `RpcValidator`
#[derive(Debug, Clone)]
pub struct RpcValidator {
    /// Validator's public key
    pub public_key: String,

    /// Number of votes for this validator
    pub votes: BigInt,

    /// Whether the validator is part of the next-block validator set.
    ///
    /// Older nodes omit the field; absent means `false`, so it is only
    /// rendered when set.
    pub active: bool,
}

impl RpcValidator {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "publickey".to_string(),
            Value::String(self.public_key.clone()),
        );
        json.insert("votes".to_string(), Value::String(self.votes.to_string()));
        if self.active {
            json.insert("active".to_string(), Value::Bool(self.active));
        }
        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let public_key = json
                .get("publickey")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'publickey' field")?;

            let votes_token = json
                .get("votes")
                .ok_or("Missing or invalid 'votes' field")?;
            let votes = parse_number_or_string_token(
                votes_token,
                "votes",
                "Invalid 'votes' field",
                |value| BigInt::from(value as i64),
            )?;

            let active = json
                .get("active")
                .is_some_and(neo_primitives::codec::json::as_csharp_boolean);

            Ok(Self {
                public_key,
                votes,
                active,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(RpcValidator, RpcValidator::to_json, RpcValidator::from_json);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result_array;
    use super::*;

    #[test]
    fn rpc_validator_roundtrip() {
        let validator = RpcValidator {
            public_key: "03abcdef".to_string(),
            votes: BigInt::from(123_456u64),
            active: true,
        };
        let json = validator.to_json();
        let parsed = RpcValidator::from_json(&json).expect("validator");
        assert_eq!(parsed.public_key, validator.public_key);
        assert_eq!(parsed.votes, validator.votes);
        assert!(parsed.active);
    }

    #[test]
    fn rpc_validator_rejects_invalid_votes() {
        let mut json = Map::new();
        json.insert("publickey".to_string(), Value::String("03abcdef".into()));
        json.insert("votes".to_string(), Value::String("not-a-number".into()));

        assert!(RpcValidator::from_json(&json).is_err());
    }

    #[test]
    fn rpc_validator_accepts_numeric_votes() {
        let mut json = Map::new();
        json.insert("publickey".to_string(), Value::String("03abcdef".into()));
        json.insert(
            "votes".to_string(),
            neo_primitives::codec::json::number_value(5f64),
        );

        let parsed = RpcValidator::from_json(&json).expect("validator");
        assert_eq!(parsed.votes, BigInt::from(5));
    }

    #[test]
    fn validators_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result_array("getnextblockvalidatorsasync") else {
            return;
        };
        let parsed = expected
            .iter()
            .filter(|entry| !entry.is_null())
            .filter_map(|token| token.as_object())
            .filter_map(|obj| RpcValidator::from_json(obj).ok())
            .collect::<Vec<_>>();
        let actual = parsed
            .iter()
            .map(|validator| Value::Object(validator.to_json()))
            .collect::<Vec<_>>();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }
}
