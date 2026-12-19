// Copyright (C) 2015-2025 The Neo Project.
//
// policy_api.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use crate::client::{ContractClient, RpcClient, RpcError, RpcUtility};
use neo_execution::NativeContract;
use neo_execution::native::PolicyContract;
use neo_primitives::UInt160;
use num_bigint::BigInt;
use num_traits::cast::ToPrimitive;
use std::sync::Arc;

/// Get Policy info by RPC API
/// Matches C# `PolicyAPI`
#[derive(Debug)]
pub struct PolicyApi {
    /// Base contract client functionality
    contract_client: ContractClient,
    /// Policy contract script hash
    script_hash: UInt160,
}

impl PolicyApi {
    /// `PolicyAPI` Constructor
    /// Matches C# constructor
    #[must_use]
    pub fn new(rpc_client: Arc<RpcClient>) -> Self {
        Self {
            contract_client: ContractClient::new(rpc_client),
            script_hash: PolicyContract::new().hash(),
        }
    }

    /// Invokes the no-argument `method` of the policy contract and reads the
    /// integer it returns.
    async fn invoke_integer(&self, method: &str) -> Result<BigInt, RpcError> {
        let result = self
            .contract_client
            .test_invoke(&self.script_hash, method, vec![])
            .await?;
        crate::client::nep17_api::ensure_halt_result(&result, method)?;
        let stack_item = result.stack.first().ok_or("No result returned")?;
        Ok(RpcUtility::stack_value_to_bigint(stack_item)?)
    }

    /// Get Fee Factor
    /// Matches C# `GetExecFeeFactorAsync`
    pub async fn get_exec_fee_factor(&self) -> Result<u32, RpcError> {
        Ok(self
            .invoke_integer("getExecFeeFactor")
            .await?
            .to_u32()
            .ok_or("Invalid fee factor value")?)
    }

    /// Get Storage Price
    /// Matches C# `GetStoragePriceAsync`
    pub async fn get_storage_price(&self) -> Result<u32, RpcError> {
        Ok(self
            .invoke_integer("getStoragePrice")
            .await?
            .to_u32()
            .ok_or("Invalid storage price value")?)
    }

    /// Get Network Fee Per Byte
    /// Matches C# `GetFeePerByteAsync`
    pub async fn get_fee_per_byte(&self) -> Result<i64, RpcError> {
        Ok(self
            .invoke_integer("getFeePerByte")
            .await?
            .to_i64()
            .ok_or("Invalid fee per byte value")?)
    }

    /// Get Policy Blocked Accounts
    /// Matches C# `IsBlockedAsync`
    pub async fn is_blocked(&self, account: &UInt160) -> Result<bool, RpcError> {
        let script = crate::client::contract_script::build_hash160_call_script(
            &self.script_hash,
            "isBlocked",
            account,
            neo_primitives::CallFlags::ALL,
        )?;
        let result = self
            .contract_client
            .rpc_client()
            .invoke_script(&script)
            .await?;
        crate::client::nep17_api::ensure_halt_result(&result, "isBlocked")?;

        let stack_item = result.stack.first().ok_or("No result returned")?;

        Ok(RpcUtility::stack_value_to_bool(stack_item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::contract_script::build_dynamic_call_script;
    use crate::client::test_helpers::{
        integer_stack_item, invoke_response, localhost_binding_permitted, mock_invokescript,
    };
    use base64::{Engine as _, engine::general_purpose};
    use mockito::Server;
    use neo_primitives::CallFlags;
    use reqwest::Url;
    use serde_json::{Map, Value};
    use std::sync::Arc;

    fn policy_script(operation: &str, args: &[serde_json::Value]) -> Vec<u8> {
        build_dynamic_call_script(
            &PolicyContract::new().hash(),
            operation,
            args,
            CallFlags::ALL,
        )
        .expect("policy script")
    }

    fn invoke_response_item(stack_item: Map<String, Value>) -> String {
        invoke_response(vec![Value::Object(stack_item)], 0)
    }

    fn boolean_stack_item(value: bool) -> Map<String, Value> {
        let mut item = Map::new();
        item.insert("type".to_string(), Value::String("Boolean".to_string()));
        item.insert("value".to_string(), Value::Bool(value));
        item
    }

    #[tokio::test]
    async fn policy_api_get_exec_fee_factor_reads_integer() {
        if !localhost_binding_permitted() {
            return;
        }

        let mut server = Server::new_async().await;
        let script = policy_script("getExecFeeFactor", &[]);
        let script_b64 = general_purpose::STANDARD.encode(script);
        let response = invoke_response_item(integer_stack_item(30));
        mock_invokescript(&mut server, &script_b64, &response);

        let url = Url::parse(&server.url()).expect("server url");
        let client = RpcClient::builder(url).build().expect("client");
        let api = PolicyApi::new(Arc::new(client));

        let result = api.get_exec_fee_factor().await.expect("fee factor");
        assert_eq!(result, 30);
    }

    #[tokio::test]
    async fn policy_api_get_storage_price_reads_integer() {
        if !localhost_binding_permitted() {
            return;
        }

        let mut server = Server::new_async().await;
        let script = policy_script("getStoragePrice", &[]);
        let script_b64 = general_purpose::STANDARD.encode(script);
        let response = invoke_response_item(integer_stack_item(100_000));
        mock_invokescript(&mut server, &script_b64, &response);

        let url = Url::parse(&server.url()).expect("server url");
        let client = RpcClient::builder(url).build().expect("client");
        let api = PolicyApi::new(Arc::new(client));

        let result = api.get_storage_price().await.expect("storage price");
        assert_eq!(result, 100_000);
    }

    #[tokio::test]
    async fn policy_api_get_fee_per_byte_reads_integer() {
        if !localhost_binding_permitted() {
            return;
        }

        let mut server = Server::new_async().await;
        let script = policy_script("getFeePerByte", &[]);
        let script_b64 = general_purpose::STANDARD.encode(script);
        let response = invoke_response_item(integer_stack_item(1_000));
        mock_invokescript(&mut server, &script_b64, &response);

        let url = Url::parse(&server.url()).expect("server url");
        let client = RpcClient::builder(url).build().expect("client");
        let api = PolicyApi::new(Arc::new(client));

        let result = api.get_fee_per_byte().await.expect("fee per byte");
        assert_eq!(result, 1_000);
    }

    #[tokio::test]
    async fn policy_api_is_blocked_reads_boolean() {
        if !localhost_binding_permitted() {
            return;
        }

        let mut server = Server::new_async().await;
        let account = UInt160::zero();
        let script = crate::client::contract_script::build_hash160_call_script(
            &PolicyContract::new().hash(),
            "isBlocked",
            &account,
            CallFlags::ALL,
        )
        .expect("policy script");
        let script_b64 = general_purpose::STANDARD.encode(script);
        let response = invoke_response_item(boolean_stack_item(true));
        mock_invokescript(&mut server, &script_b64, &response);

        let url = Url::parse(&server.url()).expect("server url");
        let client = RpcClient::builder(url).build().expect("client");
        let api = PolicyApi::new(Arc::new(client));

        let result = api.is_blocked(&account).await.expect("is blocked");
        assert!(result);
    }

    #[tokio::test]
    async fn policy_api_rejects_faulted_invoke_results() {
        if !localhost_binding_permitted() {
            return;
        }

        let mut server = Server::new_async().await;
        let script = policy_script("getFeePerByte", &[]);
        let script_b64 = general_purpose::STANDARD.encode(script);
        let fault_body = r#"{
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "script": "",
                "state": "FAULT",
                "gasconsumed": "100",
                "exception": "boom",
                "stack": [{"type": "Integer", "value": "0"}]
            }
        }"#;
        mock_invokescript(&mut server, &script_b64, fault_body);

        let url = Url::parse(&server.url()).expect("server url");
        let client = RpcClient::builder(url).build().expect("client");
        let api = PolicyApi::new(Arc::new(client));
        let err = api
            .get_fee_per_byte()
            .await
            .expect_err("FAULT result must fail");
        assert!(matches!(err, RpcError::InvalidResponse { .. }));
    }
}
