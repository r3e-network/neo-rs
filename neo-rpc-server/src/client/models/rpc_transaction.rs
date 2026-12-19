// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_transaction.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::vm_state_utils::{vm_state_from_str, vm_state_to_string};
use neo_primitives::UInt256;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Transaction;
use neo_vm::VmState;
use serde_json::{Map, Value};

/// RPC transaction information matching C# `RpcTransaction`
#[derive(Debug, Clone)]
pub struct RpcTransaction {
    /// The transaction
    pub transaction: Transaction,

    /// Block hash if confirmed
    pub block_hash: Option<UInt256>,

    /// Number of confirmations
    pub confirmations: Option<u32>,

    /// Block timestamp
    pub block_time: Option<u64>,

    /// VM execution state
    pub vm_state: Option<VmState>,
}

impl RpcTransaction {
    /// Converts to JSON
    /// Matches C# `ToJson`
    pub fn to_json(&self, protocol_settings: &ProtocolSettings) -> Map<String, Value> {
        let mut json =
            super::super::utility::transaction_to_json(&self.transaction, protocol_settings);

        if let Some(confirmations) = self.confirmations {
            if let Some(ref block_hash) = self.block_hash {
                json.insert(
                    "blockhash".to_string(),
                    Value::String(block_hash.to_string()),
                );
            }
            json.insert(
                "confirmations".to_string(),
                neo_primitives::codec::json::number_value(f64::from(confirmations)),
            );

            if let Some(block_time) = self.block_time {
                json.insert(
                    "blocktime".to_string(),
                    neo_primitives::codec::json::number_value(block_time as f64),
                );
            }

            if let Some(ref vm_state) = self.vm_state {
                json.insert(
                    "vmstate".to_string(),
                    Value::String(vm_state_to_string(*vm_state)),
                );
            }
        }

        json
    }

    /// Creates from JSON
    /// Matches C# `FromJson`
    pub fn from_json(
        json: &Map<String, Value>,
        protocol_settings: &ProtocolSettings,
    ) -> Result<Self, crate::client::client_error::ClientRpcError> {
        let result: Result<_, String> = (|| {
            let transaction = super::super::utility::transaction_from_json(json, protocol_settings)
                .map_err(|e| e.to_string())?;

            let (block_hash, confirmations, block_time, vm_state) =
                if json.get("confirmations").is_some() {
                    let block_hash = json
                        .get("blockhash")
                        .and_then(neo_primitives::codec::json::as_csharp_string)
                        .and_then(|s| UInt256::parse(&s).ok());

                    let confirmations = json
                        .get("confirmations")
                        .and_then(neo_primitives::codec::json::as_csharp_number)
                        .map(|n| n as u32);

                    let block_time = json
                        .get("blocktime")
                        .and_then(neo_primitives::codec::json::as_csharp_number)
                        .map(|n| n as u64);

                    let vm_state = json
                        .get("vmstate")
                        .and_then(neo_primitives::codec::json::as_csharp_string)
                        .and_then(|s| vm_state_from_str(&s));

                    (block_hash, confirmations, block_time, vm_state)
                } else {
                    (None, None, None, None)
                };

            Ok(Self {
                transaction,
                block_hash,
                confirmations,
                block_time,
                vm_state,
            })
        })();
        result.map_err(|err| {
            crate::client::client_error::ClientRpcError::invalid_params().with_data(err)
        })
    }
}

wire_serde!(
    RpcTransaction,
    RpcTransaction::to_json,
    RpcTransaction::from_json,
    render ProtocolSettings::default_settings()
);

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{assert_serde_wire_roundtrip, rpc_case_result};
    use super::*;

    #[test]
    fn transaction_to_json_matches_rpc_test_case() {
        let Some(expected) = rpc_case_result("getrawtransactionasync") else {
            return;
        };
        let settings = ProtocolSettings::default_settings();
        let parsed = RpcTransaction::from_json(&expected, &settings).expect("parse");
        let actual = parsed.to_json(&settings);
        assert_eq!(
            serde_json::to_string(&expected).unwrap(),
            serde_json::to_string(&actual).unwrap()
        );
        assert_serde_wire_roundtrip::<RpcTransaction>("transaction", &expected);
    }
}
