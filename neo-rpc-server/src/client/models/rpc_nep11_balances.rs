// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_nep11_balances.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::utility::{
    NepBalanceFieldRefs, balance_list_to_json, insert_nep_balance_fields, object_array,
    parse_balance_list, parse_nep_balance_fields, parse_object_array_lossy, required_string,
};
use neo_cryptography::Hex;
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use num_bigint::BigInt;
use serde_json::{Map, Value};

/// NEP11 balances for an address matching C# `RpcNep11Balances`.
#[derive(Debug, Clone)]
pub struct RpcNep11Balances {
    /// User script hash.
    pub user_script_hash: UInt160,
    /// List of NEP11 asset balances.
    pub balances: Vec<RpcNep11Balance>,
}

impl RpcNep11Balances {
    /// Converts to JSON.
    #[must_use]
    pub fn to_json(&self, protocol_settings: &ProtocolSettings) -> Map<String, Value> {
        balance_list_to_json(
            &self.balances,
            &self.user_script_hash,
            protocol_settings,
            RpcNep11Balance::to_json,
        )
    }

    /// Creates from JSON.
    pub fn from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let (balances, user_script_hash) =
                parse_balance_list(json, protocol_settings, |obj| {
                    RpcNep11Balance::from_json(obj).map_err(|e| e.to_string())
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

/// Individual NEP11 balance per asset.
#[derive(Debug, Clone)]
pub struct RpcNep11Balance {
    /// Asset hash.
    pub asset_hash: UInt160,
    /// Asset name.
    pub name: String,
    /// Symbol.
    pub symbol: String,
    /// Decimals.
    pub decimals: u8,
    /// Tokens held for this asset.
    pub tokens: Vec<RpcNep11TokenBalance>,
}

impl RpcNep11Balance {
    /// Converts this NEP-11 asset balance to its JSON object representation.
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "assethash".to_string(),
            Value::String(self.asset_hash.to_string()),
        );
        json.insert("name".to_string(), Value::String(self.name.clone()));
        json.insert("symbol".to_string(), Value::String(self.symbol.clone()));
        json.insert(
            "decimals".to_string(),
            Value::String(self.decimals.to_string()),
        );
        json.insert(
            "tokens".to_string(),
            object_array(&self.tokens, RpcNep11TokenBalance::to_json),
        );
        json
    }

    /// Parses a NEP-11 asset balance from its JSON object representation.
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let asset_hash_str = required_string(json, "assethash")?;
            let asset_hash = UInt160::parse(&asset_hash_str)
                .map_err(|_| format!("Invalid asset hash: {asset_hash_str}"))?;

            let name = json
                .get("name")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .unwrap_or_default();
            let symbol = json
                .get("symbol")
                .and_then(neo_primitives::codec::json::as_csharp_string)
                .unwrap_or_default();

            let decimals_token = json.get("decimals");
            let decimals =
                match decimals_token.and_then(neo_primitives::codec::json::as_csharp_string) {
                    Some(text) => text.parse::<u8>().unwrap_or(0),
                    None => decimals_token
                        .and_then(neo_primitives::codec::json::as_csharp_number)
                        .map_or(0, |n| n as u8),
                };

            let tokens = parse_object_array_lossy(json, "tokens", |obj| {
                RpcNep11TokenBalance::from_json(obj).map_err(|e| e.to_string())
            });

            Ok(Self {
                asset_hash,
                name,
                symbol,
                decimals,
                tokens,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

/// Balance of a specific NEP11 token id.
#[derive(Debug, Clone)]
pub struct RpcNep11TokenBalance {
    /// Token id bytes.
    pub token_id: Vec<u8>,
    /// Amount.
    pub amount: BigInt,
    /// Last updated block.
    pub last_updated_block: u32,
}

impl RpcNep11TokenBalance {
    /// Converts this NEP-11 token balance entry to its JSON object representation.
    #[must_use]
    pub fn to_json(&self) -> Map<String, Value> {
        let mut json = Map::new();
        json.insert(
            "tokenid".to_string(),
            Value::String(Hex::encode(&self.token_id)),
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

    /// Parses a NEP-11 token balance entry from its JSON object representation.
    pub fn from_json(
        json: &Map<String, Value>,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let token_id_str = required_string(json, "tokenid")?;
            let token_id = Hex::try_decode(token_id_str.trim_start_matches("0x"))
                .map_err(|_| format!("Invalid tokenid: {token_id_str}"))?;

            let fields = parse_nep_balance_fields(json)?;

            Ok(Self {
                token_id,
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
    RpcNep11Balances,
    RpcNep11Balances::to_json,
    RpcNep11Balances::from_json,
    render ProtocolSettings::default_settings()
);

wire_serde!(
    RpcNep11Balance,
    RpcNep11Balance::to_json,
    RpcNep11Balance::from_json
);

wire_serde!(
    RpcNep11TokenBalance,
    RpcNep11TokenBalance::to_json,
    RpcNep11TokenBalance::from_json
);

#[cfg(test)]
mod tests {
    use super::*;
    use neo_wallets::helper::Helper as WalletHelper;

    #[test]
    fn token_balance_roundtrip() {
        let entry = RpcNep11TokenBalance {
            token_id: vec![0x01],
            amount: BigInt::from(42),
            last_updated_block: 7,
        };
        let json = entry.to_json();
        let parsed = RpcNep11TokenBalance::from_json(&json).unwrap();
        assert_eq!(parsed.token_id, entry.token_id);
        assert_eq!(parsed.amount, entry.amount);
        assert_eq!(parsed.last_updated_block, entry.last_updated_block);
    }

    #[test]
    fn token_balance_to_json_keeps_tokenid_before_shared_fields() {
        let entry = RpcNep11TokenBalance {
            token_id: vec![0x01, 0x02],
            amount: BigInt::from(42),
            last_updated_block: 7,
        };

        assert_eq!(
            serde_json::to_string(&entry.to_json()).unwrap(),
            r#"{"tokenid":"0102","amount":"42","lastupdatedblock":7}"#
        );
    }

    #[test]
    fn balances_roundtrip() {
        let settings = ProtocolSettings::default_settings();
        let entry = RpcNep11TokenBalance {
            token_id: vec![0x01],
            amount: BigInt::from(5),
            last_updated_block: 3,
        };
        let balance = RpcNep11Balance {
            asset_hash: UInt160::zero(),
            name: "Test".to_string(),
            symbol: "T".to_string(),
            decimals: 0,
            tokens: vec![entry.clone()],
        };
        let balances = RpcNep11Balances {
            user_script_hash: UInt160::zero(),
            balances: vec![balance.clone()],
        };
        let json = balances.to_json(&settings);
        let parsed = RpcNep11Balances::from_json(&json, &settings).unwrap();
        assert_eq!(parsed.user_script_hash, balances.user_script_hash);
        assert_eq!(parsed.balances.len(), 1);
        assert_eq!(parsed.balances[0].asset_hash, balance.asset_hash);
        assert_eq!(parsed.balances[0].tokens[0].amount, entry.amount);
    }

    #[test]
    fn balances_and_tokens_arrays_keep_lossy_parse_behavior() {
        let settings = ProtocolSettings::default_settings();

        let valid_token = RpcNep11TokenBalance {
            token_id: vec![0x01],
            amount: BigInt::from(5),
            last_updated_block: 3,
        }
        .to_json();

        let mut malformed_token = Map::new();
        malformed_token.insert("tokenid".to_string(), Value::String("01".to_string()));

        let tokens = vec![
            Value::Object(valid_token),
            Value::Null,
            Value::String("not an object".to_string()),
            Value::Object(malformed_token),
        ];

        let mut valid_balance = RpcNep11Balance {
            asset_hash: UInt160::zero(),
            name: "Test".to_string(),
            symbol: "T".to_string(),
            decimals: 0,
            tokens: Vec::new(),
        }
        .to_json();
        valid_balance.insert("tokens".to_string(), Value::Array(tokens));

        let mut malformed_balance = Map::new();
        malformed_balance.insert(
            "name".to_string(),
            Value::String("missing hash".to_string()),
        );

        let balances = vec![
            Value::Object(valid_balance),
            Value::Null,
            Value::String("not an object".to_string()),
            Value::Object(malformed_balance),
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

        let parsed = RpcNep11Balances::from_json(&root, &settings).unwrap();
        assert_eq!(parsed.balances.len(), 1);
        assert_eq!(parsed.balances[0].tokens.len(), 1);
        assert_eq!(parsed.balances[0].tokens[0].amount, BigInt::from(5));

        let wire = Value::Object(parsed.to_json(&settings));
        let via_serde = serde_json::to_value(&parsed).expect("serialize");
        assert_eq!(via_serde, serde_json::to_value(&wire).expect("wire value"));
        assert_eq!(via_serde["balance"][0]["tokens"][0]["tokenid"], "01");
        let roundtrip: RpcNep11Balances = serde_json::from_value(via_serde).expect("deserialize");
        assert_eq!(roundtrip.balances[0].tokens[0].amount, BigInt::from(5));
    }
}
