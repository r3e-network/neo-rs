// Copyright (C) 2015-2025 The Neo Project.
//
// transaction_manager_factory.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use crate::client::{RpcClient, RpcError, TransactionManager};
use neo_protocol::payloads::{Signer, Transaction, TransactionAttribute};
use neo_vm::VmState;
use std::sync::Arc;

/// Factory for creating `TransactionManager` instances
/// Matches C# `TransactionManagerFactory`
#[derive(Debug)]
pub struct TransactionManagerFactory {
    /// The RPC client instance
    rpc_client: Arc<RpcClient>,
}

impl TransactionManagerFactory {
    /// `TransactionManagerFactory` Constructor
    /// Matches C# constructor
    #[must_use]
    pub const fn new(rpc_client: Arc<RpcClient>) -> Self {
        Self { rpc_client }
    }

    /// Create an unsigned Transaction object with given parameters
    /// Matches C# `MakeTransactionAsync`
    pub async fn make_transaction(
        &self,
        script: &[u8],
        signers: &[Signer],
    ) -> Result<TransactionManager, RpcError> {
        // Invoke script to get gas consumption
        let invoke_result = self
            .rpc_client
            .invoke_script_with_signers(script, signers)
            .await?;
        Self::ensure_invoke_succeeded(&invoke_result)?;

        self.make_transaction_with_fee(script, invoke_result.system_fee()?, signers, &[])
            .await
    }

    /// Create an unsigned Transaction object with given parameters and attributes
    /// Matches C# `MakeTransactionAsync` with attributes
    pub async fn make_transaction_with_attributes(
        &self,
        script: &[u8],
        signers: &[Signer],
        attributes: &[TransactionAttribute],
    ) -> Result<TransactionManager, RpcError> {
        // Invoke script to get gas consumption
        let invoke_result = self
            .rpc_client
            .invoke_script_with_signers(script, signers)
            .await?;
        Self::ensure_invoke_succeeded(&invoke_result)?;

        self.make_transaction_with_fee(script, invoke_result.system_fee()?, signers, attributes)
            .await
    }

    fn ensure_invoke_succeeded(
        invoke_result: &crate::client::models::RpcInvokeResult,
    ) -> Result<(), RpcError> {
        if invoke_result.state == VmState::FAULT {
            let reason = invoke_result
                .exception
                .as_deref()
                .filter(|msg| !msg.is_empty())
                .unwrap_or("VM execution faulted");
            return Err(RpcError::Other(format!(
                "Transaction invoke faulted: {reason}"
            )));
        }
        Ok(())
    }

    /// Create an unsigned Transaction object with given parameters and system fee
    /// Matches C# `MakeTransactionAsync` with systemFee parameter
    pub async fn make_transaction_with_fee(
        &self,
        script: &[u8],
        system_fee: i64,
        signers: &[Signer],
        attributes: &[TransactionAttribute],
    ) -> Result<TransactionManager, RpcError> {
        // Get current block count (RPC returns height + 1)
        let block_count = self.rpc_client.get_block_count().await?;
        let current_height = block_count.saturating_sub(1);

        // Generate random nonce
        let nonce = neo_primitives::random::random_u32();

        // Create transaction
        let mut tx = Transaction::new();
        tx.set_nonce(nonce);
        tx.set_script(script.to_vec());
        tx.set_signers(signers.to_vec());
        tx.set_valid_until_block(
            current_height.saturating_sub(1).saturating_add(
                self.rpc_client
                    .protocol_settings
                    .max_valid_until_block_increment,
            ),
        );
        tx.set_system_fee(system_fee);
        tx.set_attributes(attributes.to_vec());
        tx.set_witnesses(Vec::new());

        Ok(TransactionManager::new(tx, self.rpc_client.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::test_helpers::{
        localhost_binding_permitted, mock_invokescript_any, rpc_response,
    };
    use mockito::Server;
    use reqwest::Url;
    use serde_json::{Map, Value};

    #[tokio::test]
    async fn make_transaction_rejects_fault_invoke_result() {
        if !localhost_binding_permitted() {
            return;
        }
        let mut server = Server::new_async().await;
        let mut payload = Map::new();
        payload.insert("script".to_string(), Value::String("AA==".to_string()));
        payload.insert("state".to_string(), Value::String("FAULT".to_string()));
        payload.insert(
            "gasconsumed".to_string(),
            Value::String("100000".to_string()),
        );
        payload.insert(
            "exception".to_string(),
            Value::String("ASSERT failed".to_string()),
        );
        payload.insert("stack".to_string(), Value::Array(Vec::new()));

        let body = rpc_response(Value::Object(payload));
        mock_invokescript_any(&mut server, &body);

        let url = Url::parse(&server.url()).expect("url");
        let client = Arc::new(RpcClient::builder(url).build().expect("client"));
        let factory = TransactionManagerFactory::new(client);

        let err = factory.make_transaction(&[0x40], &[]).await.unwrap_err();
        assert!(err.to_string().contains("ASSERT failed"));

        let err_attr = factory
            .make_transaction_with_attributes(&[0x40], &[], &[])
            .await
            .unwrap_err();
        assert!(err_attr.to_string().contains("ASSERT failed"));
    }
}
