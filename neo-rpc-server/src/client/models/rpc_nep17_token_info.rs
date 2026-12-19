// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_nep17_token_info.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use num_bigint::BigInt;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::fmt;

/// NEP17 token information matching C# `RpcNep17TokenInfo`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcNep17TokenInfo {
    /// Token name
    pub name: String,

    /// Token symbol
    pub symbol: String,

    /// Number of decimals
    pub decimals: u8,

    /// Total supply
    #[serde(rename = "totalsupply", with = "bigint_decimal_string")]
    pub total_supply: BigInt,

    /// Optional balance for a specific address
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_bigint_decimal_string"
    )]
    pub balance: Option<BigInt>,

    /// Optional last updated block
    #[serde(
        rename = "lastupdatedblock",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_updated_block: Option<u32>,
}

mod bigint_decimal_string {
    use super::*;

    struct BigIntVisitor;

    impl de::Visitor<'_> for BigIntVisitor {
        type Value = BigInt;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a decimal integer string or integer")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
            if value.len() > 128 {
                return Err(E::custom("BigInt string exceeds maximum decimal length"));
            }
            value
                .parse::<BigInt>()
                .map_err(|e| E::custom(format!("invalid BigInt string '{value}': {e}")))
        }

        fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
            Ok(BigInt::from(value))
        }

        fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
            Ok(BigInt::from(value))
        }
    }

    pub(super) fn serialize<S: Serializer>(
        value: &BigInt,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BigInt, D::Error> {
        deserializer.deserialize_any(BigIntVisitor)
    }
}

mod opt_bigint_decimal_string {
    use super::*;

    struct OptBigIntVisitor;

    impl<'de> de::Visitor<'de> for OptBigIntVisitor {
        type Value = Option<BigInt>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an optional decimal integer string or integer")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            bigint_decimal_string::deserialize(deserializer).map(Some)
        }
    }

    pub(super) fn serialize<S: Serializer>(
        value: &Option<BigInt>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(inner) => serializer.serialize_str(&inner.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<BigInt>, D::Error> {
        deserializer.deserialize_option(OptBigIntVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_info_roundtrip() {
        let info = RpcNep17TokenInfo {
            name: "TestToken".to_string(),
            symbol: "TT".to_string(),
            decimals: 8,
            total_supply: BigInt::from(1_000_000),
            balance: Some(BigInt::from(42)),
            last_updated_block: Some(123),
        };
        let json = serde_json::to_string(&info).unwrap();
        let wire: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(wire["totalsupply"], "1000000");
        assert_eq!(wire["balance"], "42");
        assert_eq!(wire["lastupdatedblock"], 123);
        assert!(wire.get("total_supply").is_none());
        assert!(wire.get("last_updated_block").is_none());

        let parsed: RpcNep17TokenInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.name, info.name);
        assert_eq!(parsed.symbol, info.symbol);
        assert_eq!(parsed.decimals, info.decimals);
        assert_eq!(parsed.total_supply, info.total_supply);
        assert_eq!(parsed.balance, info.balance);
        assert_eq!(parsed.last_updated_block, info.last_updated_block);

        // Accepts integer wire forms and omitted optional fields too.
        let parsed_int: RpcNep17TokenInfo = serde_json::from_str(
            r#"{"name":"NEO","symbol":"NEO","decimals":0,"totalsupply":100000000}"#,
        )
        .unwrap();
        assert_eq!(parsed_int.total_supply, BigInt::from(100_000_000));
        assert!(parsed_int.balance.is_none());
        assert!(parsed_int.last_updated_block.is_none());
    }
}
