// Copyright (C) 2015-2025 The Neo Project.
//
// utility.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

mod attributes;
mod nep;
mod parsing;
mod stack;
mod tx_json;
mod witness;
mod witness_rule;

#[allow(unused_imports)]
pub(crate) use attributes::attribute_from_json;
pub(crate) use nep::{
    NepBalanceFieldRefs, NepTransferFieldRefs, balance_list_to_json, insert_nep_balance_fields,
    insert_nep_transfer_fields, parse_balance_list, parse_nep_balance_fields,
    parse_nep_transfer_fields, parse_transfer_lists, transfer_lists_to_json,
};
pub(crate) use parsing::optional_string;
pub(crate) use parsing::{base64_string_token, optional_base64_field_lossy};
#[allow(unused_imports)]
pub(crate) use parsing::{
    cloned_token_array, empty_array, insert_optional_string, jtoken_to_serde, object_array,
    object_array_from_iter, optional_script_hash_or_address_lossy, optional_string_or_null,
    parse_base64_token, parse_i64_token, parse_nonce_token, parse_number_or_string_token,
    parse_object_array_lossy, parse_optional_present_token_array_strict,
    parse_optional_string_array_strict, parse_optional_token_array_strict,
    parse_oracle_response_code, parse_script_hash_or_address, parse_string_array_lossy,
    parse_u32_token, parse_u64_token, parse_uint256_array_lossy, required_address_script_hash,
    required_bigint_string, required_script_hash_or_address, required_string, required_u16_number,
    required_u32_number, required_u64_number, required_uint256, token_array,
};
pub(crate) use stack::{stack_items_from_json_field, stack_items_to_json};
pub(crate) use tx_json::signer_to_json;
#[allow(unused_imports)]
pub(crate) use witness::{
    payload_witness_from_json, payload_witness_to_json, scripts_to_witness_json, witness_to_json,
};
#[allow(unused_imports)]
pub(crate) use witness_rule::rule_from_json;

use super::client_error::ClientRpcError;
use neo_cryptography::{ECCurve, ECPoint, Hex};
use neo_execution::contract::Contract;
use neo_execution::ledger::Block;
use neo_execution::native::NativeRegistry;
use neo_primitives::UInt160;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Header as BlockHeader;
use neo_protocol::payloads::Transaction;
use neo_protocol::witness::Witness;
use neo_vm::StackValue;
use neo_wallets::KeyPair;
use neo_wallets::helper::Helper as WalletHelper;
use num_bigint::BigInt;
use serde_json::{Map, Value};
use std::sync::OnceLock;

/// Utility functions for RPC client
/// Matches C# Utility class
#[derive(Debug)]
pub struct RpcUtility;

impl RpcUtility {
    fn native_registry() -> &'static NativeRegistry {
        static REGISTRY: OnceLock<NativeRegistry> = OnceLock::new();
        REGISTRY.get_or_init(neo_execution::native::composition::standard_registry)
    }

    /// Converts a `Value` to a script hash
    /// Matches C# `ToScriptHash` extension
    pub fn to_script_hash(
        value: &Value,
        protocol_settings: &ProtocolSettings,
    ) -> Result<UInt160, ClientRpcError> {
        let address_or_script_hash = value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| ClientRpcError::invalid_params().with_data("Value is not a string"))?;

        if address_or_script_hash.len() < 40 && !address_or_script_hash.starts_with("0x") {
            WalletHelper::to_script_hash(&address_or_script_hash, protocol_settings.address_version)
                .map_err(|e| ClientRpcError::invalid_params().with_data(e))
        } else {
            UInt160::parse(&address_or_script_hash)
                .map_err(|e| ClientRpcError::invalid_params().with_data(e.to_string()))
        }
    }

    /// Converts an address or script hash string to script hash string
    /// Matches C# `AsScriptHash` extension
    #[must_use]
    pub fn as_script_hash(address_or_script_hash: &str) -> String {
        for contract in Self::native_registry().contracts() {
            if address_or_script_hash.eq_ignore_ascii_case(contract.name())
                || address_or_script_hash == contract.id().to_string()
            {
                return contract.hash().to_string();
            }
        }

        if address_or_script_hash.len() < 40 {
            address_or_script_hash.to_string()
        } else {
            match UInt160::parse(address_or_script_hash) {
                Ok(hash) => hash.to_string(),
                Err(_) => address_or_script_hash.to_string(),
            }
        }
    }

    /// Parse WIF or private key hex string to `KeyPair`
    /// Matches C# `GetKeyPair`
    pub fn key_pair(key: &str) -> Result<KeyPair, ClientRpcError> {
        if key.is_empty() {
            return Err(ClientRpcError::invalid_params().with_data("Key cannot be empty"));
        }

        let key = key.strip_prefix("0x").unwrap_or(key);

        match key.len() {
            52 => {
                // WIF format
                KeyPair::from_wif(key)
                    .map_err(|e| ClientRpcError::invalid_params().with_data(e.to_string()))
            }
            64 => {
                // Hex private key
                let bytes = Hex::try_decode(key)
                    .map_err(|e| ClientRpcError::invalid_params().with_data(e.to_string()))?;
                KeyPair::from_private_key(&bytes)
                    .map_err(|e| ClientRpcError::invalid_params().with_data(e.to_string()))
            }
            _ => Err(ClientRpcError::invalid_params().with_data("Invalid key format")),
        }
    }

    /// Parse address, scripthash or public key string to `UInt160`
    /// Matches C# `GetScriptHash`
    pub fn get_script_hash(
        account: &str,
        protocol_settings: &ProtocolSettings,
    ) -> Result<UInt160, ClientRpcError> {
        if account.is_empty() {
            return Err(ClientRpcError::invalid_params().with_data("Account cannot be empty"));
        }

        let account = account.strip_prefix("0x").unwrap_or(account);

        match account.len() {
            34 => {
                // Address
                WalletHelper::to_script_hash(account, protocol_settings.address_version)
                    .map_err(|e| ClientRpcError::invalid_params().with_data(e))
            }
            40 => {
                // Script hash
                UInt160::parse(account)
                    .map_err(|e| ClientRpcError::invalid_params().with_data(e.to_string()))
            }
            66 => {
                // Public key - Neo N3 uses secp256r1 (NIST P-256) curve
                let key_bytes = Hex::try_decode(account).map_err(|err| {
                    ClientRpcError::invalid_params()
                        .with_data(format!("Invalid public key hex: {err}"))
                })?;
                let point = ECPoint::decode_compressed_with_curve(ECCurve::Secp256r1, &key_bytes)
                    .map_err(|err| {
                    ClientRpcError::invalid_params().with_data(err.to_string())
                })?;
                let script = Contract::create_signature_redeem_script(point);
                Ok(UInt160::from_script(&script))
            }
            _ => Err(ClientRpcError::invalid_params().with_data("Invalid account format")),
        }
    }

    /// Converts a block to JSON representation.
    #[must_use]
    pub fn block_to_json(
        block: &mut Block,
        protocol_settings: &ProtocolSettings,
    ) -> Map<String, Value> {
        tx_json::block_to_json(block, protocol_settings)
    }

    /// Appends the header fields shared by block and block-header JSON
    /// (`version` through `witnesses`) to `json`.
    pub fn insert_header_fields(
        json: &mut Map<String, Value>,
        header: &BlockHeader,
        protocol_settings: &ProtocolSettings,
    ) {
        tx_json::insert_header_fields(json, header, protocol_settings);
    }

    /// Parses a block header from JSON
    pub fn header_from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<BlockHeader, ClientRpcError> {
        tx_json::header_from_json(json, protocol_settings)
            .map_err(|e| ClientRpcError::invalid_params().with_data(e))
    }

    /// Converts JSON to a block
    /// Matches C# `BlockFromJson`
    pub fn block_from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Block, ClientRpcError> {
        tx_json::block_from_json(json, protocol_settings)
            .map_err(|e| ClientRpcError::invalid_params().with_data(e))
    }

    /// Converts a transaction to JSON
    /// Matches C# `TransactionToJson`
    pub fn transaction_to_json(
        tx: &Transaction,
        protocol_settings: &ProtocolSettings,
    ) -> Map<String, Value> {
        tx_json::transaction_to_json(tx, protocol_settings)
    }

    /// Converts JSON to a transaction
    /// Matches C# `TransactionFromJson`
    pub fn transaction_from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Transaction, ClientRpcError> {
        tx_json::transaction_from_json(json, protocol_settings)
            .map_err(|e| ClientRpcError::invalid_params().with_data(e))
    }

    /// Converts a `neo-json` representation of a stack item into `neo-vm-rs`.
    pub fn stack_item_from_json(json: &Map<String, Value>) -> Result<StackValue, ClientRpcError> {
        stack::stack_item_from_json(json).map_err(|e| ClientRpcError::invalid_params().with_data(e))
    }

    /// Converts a `neo-vm-rs` stack value into a `neo-json` representation.
    pub fn stack_item_to_json(item: &StackValue) -> Result<Map<String, Value>, ClientRpcError> {
        stack::stack_item_to_json(item)
            .map_err(|e| ClientRpcError::internal_server_error().with_data(e))
    }

    /// Converts an RPC stack value with the VM integer rules, which bound a
    /// byte value to 32 bytes.
    pub fn stack_value_to_bigint(value: &StackValue) -> Result<BigInt, ClientRpcError> {
        stack::stack_value_to_bigint(value)
            .map_err(|e| ClientRpcError::invalid_params().with_data(e))
    }

    /// Converts an RPC stack value using NeoVM truthiness rules.
    #[must_use]
    pub fn stack_value_to_bool(value: &StackValue) -> bool {
        stack::stack_value_to_bool(value)
    }

    /// Converts an RPC stack value to a display/API string.
    pub fn stack_value_to_string(value: &StackValue) -> Result<String, ClientRpcError> {
        stack::stack_value_to_string(value)
            .map_err(|e| ClientRpcError::invalid_params().with_data(e))
    }

    /// Creates a witness from JSON (invocation/verification scripts encoded as base64).
    pub fn witness_from_json(json: &Map<String, Value>) -> Result<Witness, ClientRpcError> {
        witness::witness_from_json(json).map_err(|e| ClientRpcError::invalid_params().with_data(e))
    }

    /// Parses a witness rule from JSON (RPC utility parity).
    pub fn rule_from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<neo_primitives::codec::witness_rule::WitnessRule, ClientRpcError> {
        witness_rule::rule_from_json(json, protocol_settings)
            .map_err(|e| ClientRpcError::invalid_params().with_data(e))
    }
}

/// Public wrappers matching the historical `crate::client::utility::function` style.
pub(crate) fn block_to_json(
    block: &mut Block,
    protocol_settings: &ProtocolSettings,
) -> Map<String, Value> {
    RpcUtility::block_to_json(block, protocol_settings)
}

pub(crate) fn block_from_json(
    json: &Map<String, Value>,
    protocol_settings: &ProtocolSettings,
) -> Result<Block, ClientRpcError> {
    RpcUtility::block_from_json(json, protocol_settings)
}

pub(crate) fn transaction_to_json(
    tx: &Transaction,
    protocol_settings: &ProtocolSettings,
) -> Map<String, Value> {
    RpcUtility::transaction_to_json(tx, protocol_settings)
}

pub(crate) fn transaction_from_json(
    json: &Map<String, Value>,
    protocol_settings: &ProtocolSettings,
) -> Result<Transaction, ClientRpcError> {
    RpcUtility::transaction_from_json(json, protocol_settings)
}

pub(crate) fn stack_item_from_json(
    json: &Map<String, Value>,
) -> Result<StackValue, ClientRpcError> {
    RpcUtility::stack_item_from_json(json)
}

pub(crate) fn stack_item_to_json(item: &StackValue) -> Result<Map<String, Value>, ClientRpcError> {
    RpcUtility::stack_item_to_json(item)
}

pub(crate) fn witness_from_json(json: &Map<String, Value>) -> Result<Witness, ClientRpcError> {
    RpcUtility::witness_from_json(json)
}

#[cfg(test)]
mod tests;
