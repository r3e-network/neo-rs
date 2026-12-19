// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_nep17_balances.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{
    NepBalanceFieldRefs, balance_list_to_json, insert_nep_balance_fields, parse_balance_list,
    parse_nep_balance_fields, required_script_hash_or_address,
};
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use num_bigint::BigInt;
use serde_json::{Map, Value};

/// NEP17 balances for an address matching C# `RpcNep17Balances`
#[derive(Debug, Clone)]
pub struct RpcNep17Balances {
    /// User script hash
    pub user_script_hash: UInt160,

    /// List of token balances
    pub balances: Vec<RpcNep17Balance>,
}

impl RpcNep17Balances {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self, protocol_settings: &ProtocolSettings) -> Map<String, Value> {
        balance_list_to_json(
            &self.balances,
            &self.user_script_hash,
            protocol_settings,
            RpcNep17Balance::to_json,
        )
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let (balances, user_script_hash) =
                parse_balance_list(json, protocol_settings, |obj| {
                    RpcNep17Balance::from_json(obj, protocol_settings).map_err(|e| e.to_string())
                })?;

            Ok(Self {
                user_script_hash,
                balances,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

/// Individual NEP17 balance entry matching C# `RpcNep17Balance`
///
/// Both serde and `to_json` / `from_json` delegate to the same C# wire format
/// (`assethash`, decimal-string `amount`, `lastupdatedblock`).
#[derive(Debug, Clone)]
pub struct RpcNep17Balance {
    /// Asset hash
    pub asset_hash: UInt160,

    /// Balance amount (wire encodes this as a decimal string)
    pub amount: BigInt,

    /// Last updated block height
    pub last_updated_block: u32,
}

impl RpcNep17Balance {
    /// Converts to JSON
    /// Matches C# `ToJson`
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "assethash".to_string(),
            Value::String(self.asset_hash.to_string()),
        );
        insert_nep_balance_fields(
            &mut json,
            NepBalanceFieldRefs {
                amount: &self.amount,
                last_updated_block: self.last_updated_block,
            },
        );
        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
        _protocol_settings: &ProtocolSettings,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let asset_hash = required_script_hash_or_address(
                json,
                "assethash",
                _protocol_settings,
                "asset hash",
            )?;
            let fields = parse_nep_balance_fields(json)?;

            Ok(Self {
                asset_hash,
                amount: fields.amount,
                last_updated_block: fields.last_updated_block,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(
    RpcNep17Balances,
    RpcNep17Balances::to_json,
    RpcNep17Balances::from_json,
    render ProtocolSettings::default_settings()
);

wire_serde!(
    RpcNep17Balance,
    RpcNep17Balance::to_json,
    RpcNep17Balance::from_json,
    parse ProtocolSettings::default_settings()
);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::rpc_case_result;
    use super::*;
    use neo_protocol::ProtocolSettings;
    use neo_wallets::helper::Helper as WalletHelper;

    #[test]
    fn balance_roundtrip() {
        let entry = RpcNep17Balance {
            asset_hash: UInt160::zero(),
            amount: BigInt::from(42),
            last_updated_block: 10,
        };
        let json = entry.to_json();
        let parsed =
            RpcNep17Balance::from_json(&json, &ProtocolSettings::default_settings()).unwrap();
        assert_eq!(parsed.asset_hash, entry.asset_hash);
        assert_eq!(parsed.amount, entry.amount);
        assert_eq!(parsed.last_updated_block, entry.last_updated_block);
    }

    #[test]
    fn balances_roundtrip() {
        let entry = RpcNep17Balance {
            asset_hash: UInt160::zero(),
            amount: BigInt::from(5),
            last_updated_block: 3,
        };
        let balances = RpcNep17Balances {
            user_script_hash: UInt160::zero(),
            balances: vec![entry.clone()],
        };
        let json = balances.to_json(&ProtocolSettings::default_settings());
        let parsed =
            RpcNep17Balances::from_json(&json, &ProtocolSettings::default_settings()).unwrap();

        assert_eq!(parsed.user_script_hash, balances.user_script_hash);
        assert_eq!(parsed.balances.len(), 1);
        assert_eq!(parsed.balances[0].amount, entry.amount);
    }

    #[test]
    fn balances_array_keeps_lossy_parse_behavior() {
        let settings = ProtocolSettings::default_settings();
        let valid = RpcNep17Balance {
            asset_hash: UInt160::zero(),
            amount: BigInt::from(5),
            last_updated_block: 3,
        }
        .to_json();

        let mut malformed = Map::new();
        malformed.insert(
            "assethash".to_string(),
            Value::String(UInt160::zero().to_string()),
        );

        let balances = vec![
            Value::Object(valid),
            Value::Null,
            Value::String("not an object".to_string()),
            Value::Object(malformed),
        ];

        let mut root = Map::new();
        root.insert("balance".to_string(), Value::Array(balances));
        root.insert(
            "address".to_string(),
            Value::String(WalletHelper::to_address(
                &UInt160::zero(),
                settings.address_version,
            )),
        );

        let parsed = RpcNep17Balances::from_json(&root, &settings).unwrap();
        assert_eq!(parsed.balances.len(), 1);
        assert_eq!(parsed.balances[0].amount, BigInt::from(5));
    }

    #[test]
    fn nep17_balances_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getnep17balancesasync") else {
            return;
        };
        let settings = ProtocolSettings::default_settings();
        let parsed = RpcNep17Balances::from_json(&expected, &settings).expect("parse");
        let actual = parsed.to_json(&settings);
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
    }

    #[test]
    fn nep17_balances_serde_matches_wire_codec() {
        let settings = ProtocolSettings::default_settings();
        let entry = RpcNep17Balance {
            asset_hash: UInt160::from([0x01; 20]),
            amount: BigInt::from(123_456_789u64),
            last_updated_block: 42,
        };
        let list = RpcNep17Balances {
            user_script_hash: UInt160::from([0x02; 20]),
            balances: vec![entry],
        };
        let wire = Value::Object(list.to_json(&settings));
        let via_serde = serde_json::to_value(&list).expect("serialize");
        assert_eq!(via_serde, serde_json::to_value(&wire).expect("wire value"));
        assert_eq!(via_serde["balance"][0]["amount"], "123456789");
        let decoded: RpcNep17Balances = serde_json::from_value(via_serde).expect("deserialize");
        assert_eq!(decoded.balances[0].amount, BigInt::from(123_456_789u64));
        assert_eq!(decoded.balances[0].last_updated_block, 42);
    }
}
