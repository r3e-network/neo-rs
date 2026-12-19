// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_unclaimed_gas.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.
use serde_json::{Map, Value};

/// Unclaimed GAS information matching C# `RpcUnclaimedGas`
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct RpcUnclaimedGas {
    /// Amount of unclaimed GAS.
    ///
    /// Kept as the exact wire text (a decimal such as `"1.00000001"`); an
    /// integer type would silently truncate the fractional part.
    pub unclaimed: String,

    /// Address
    pub address: String,
}

impl RpcUnclaimedGas {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "unclaimed".to_string(),
            Value::String(self.unclaimed.clone()),
        );
        json.insert("address".to_string(), Value::String(self.address.clone()));
        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let unclaimed = match json.get("unclaimed") {
                Some(Value::String(text)) if is_decimal(text) => text.clone(),
                Some(Value::Number(number)) => number.to_string(),
                _ => return Err("Missing or invalid 'unclaimed' field".to_string()),
            };

            let address = json
                .get("address")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .ok_or("Missing or invalid 'address' field")?;

            Ok(Self { unclaimed, address })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(
    RpcUnclaimedGas,
    RpcUnclaimedGas::to_json,
    RpcUnclaimedGas::from_json
);

/// Accepts an optional sign followed by digits with at most one decimal point.
fn is_decimal(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let mut parts = digits.split('.');
    let integral = parts
        .next()
        .is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    let fractional = parts
        .next()
        .is_none_or(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    integral && fractional && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;

    #[test]
    fn rpc_unclaimed_gas_roundtrip() {
        let gas = RpcUnclaimedGas {
            unclaimed: "1234".to_string(),
            address: "NQ7cbaBqX1p5quJDQr6b1qnBZBHae3mJzA".to_string(),
        };
        let json = gas.to_json();
        let parsed = RpcUnclaimedGas::from_json(&json).expect("unclaimed");
        assert_eq!(parsed.unclaimed, gas.unclaimed);
        assert_eq!(parsed.address, gas.address);
    }

    #[test]
    fn rpc_unclaimed_gas_keeps_the_fractional_part() {
        let mut json = Map::new();
        json.insert("unclaimed".to_string(), Value::String("1.00000001".into()));
        json.insert(
            "address".to_string(),
            Value::String("NQ7cbaBqX1p5quJDQr6b1qnBZBHae3mJzA".to_string()),
        );
        let parsed = RpcUnclaimedGas::from_json(&json).expect("unclaimed");
        assert_eq!(parsed.unclaimed, "1.00000001");
    }

    #[test]
    fn rpc_unclaimed_gas_rejects_invalid_value() {
        let mut json = Map::new();
        json.insert(
            "unclaimed".to_string(),
            Value::String("not-a-number".into()),
        );
        json.insert(
            "address".to_string(),
            Value::String("NQ7cbaBqX1p5quJDQr6b1qnBZBHae3mJzA".into()),
        );
        assert!(RpcUnclaimedGas::from_json(&json).is_err());
    }

    #[test]
    fn rpc_unclaimed_gas_accepts_numeric_value() {
        let mut json = Map::new();
        json.insert(
            "unclaimed".to_string(),
            neo_primitives::codec::json::number_value(5f64),
        );
        json.insert(
            "address".to_string(),
            Value::String("NQ7cbaBqX1p5quJDQr6b1qnBZBHae3mJzA".into()),
        );
        let parsed = RpcUnclaimedGas::from_json(&json).expect("unclaimed");
        assert_eq!(parsed.unclaimed, "5");
    }

    #[test]
    fn unclaimed_gas_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getunclaimedgasasync") else {
            return;
        };
        let parsed = RpcUnclaimedGas::from_json(&expected).expect("parse");
        let actual = parsed.to_json();
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn serde_accepts_numeric_and_decimal_wire_forms() {
        let wire: RpcUnclaimedGas = serde_json::from_str(
            r#"{"unclaimed":5,"address":"NQ7cbaBqX1p5quJDQr6b1qnBZBHae3mJzA"}"#,
        )
        .expect("deserialize numeric");
        assert_eq!(wire.unclaimed, "5");

        let reencoded = serde_json::to_string(&wire).expect("serialize");
        let roundtrip: RpcUnclaimedGas = serde_json::from_str(&reencoded).expect("roundtrip");
        assert_eq!(roundtrip, wire);
    }
}
