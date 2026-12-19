//! Transaction, block/contract state query, and submission methods for `RpcClient`.

use super::*;

impl RpcClient {
    /// Returns the block index in which the transaction is found.
    /// Matches C# `GetTransactionHeightAsync`
    pub async fn get_transaction_height(&self, tx_hash: &str) -> Result<u32, ClientRpcError> {
        let result = self
            .rpc_send_async(
                "gettransactionheight",
                vec![Value::String(tx_hash.to_string())],
            )
            .await?;
        let value = token_as_string(result, "gettransactionheight")?;
        value.parse::<u32>().map_err(|_| {
            ClientRpcError::with_code(-32603, format!("Invalid height value: {value}"))
        })
    }

    /// Returns the list of native contracts.
    /// Matches C# `GetNativeContractsAsync`
    pub async fn get_native_contracts(&self) -> Result<Vec<RpcContractState>, ClientRpcError> {
        let result = self.rpc_send_async("getnativecontracts", vec![]).await?;
        parse_object_array_result(
            &result,
            "getnativecontracts returned non-array",
            "getnativecontracts returned null entry",
            "getnativecontracts returned non-object",
            RpcContractState::from_json,
        )
    }

    /// Obtains the list of unconfirmed transactions in memory.
    /// Matches C# `GetRawMempoolAsync`
    pub async fn get_raw_mempool(&self) -> Result<Vec<String>, ClientRpcError> {
        let result = self.rpc_send_async("getrawmempool", vec![]).await?;
        let array = result
            .as_array()
            .ok_or_else(|| ClientRpcError::with_code(-32603, "getrawmempool returned non-array"))?;
        let mut hashes = Vec::with_capacity(array.len());
        for token in array.iter() {
            if token.is_null() {
                return Err(ClientRpcError::with_code(
                    -32603,
                    "getrawmempool returned null entry",
                ));
            }
            let hash = token.as_str().map(str::to_owned).ok_or_else(|| {
                ClientRpcError::with_code(-32603, "getrawmempool returned non-string entry")
            })?;
            hashes.push(hash);
        }
        Ok(hashes)
    }

    /// Obtains the list of unconfirmed transactions in memory (verified + unverified).
    /// Matches C# `GetRawMempoolBothAsync`
    pub async fn get_raw_mempool_both(&self) -> Result<RpcRawMemPool, ClientRpcError> {
        let result = self
            .rpc_send_async("getrawmempool", vec![Value::Bool(true)])
            .await?;
        let obj = token_as_object(result, "getrawmempool")?;
        RpcRawMemPool::from_json(&obj)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets NEP-17 transfers.
    pub async fn get_nep17_transfers(
        &self,
        address: &str,
        start_time: Option<u64>,
        end_time: Option<u64>,
    ) -> Result<RpcNep17Transfers, ClientRpcError> {
        let mut params = vec![Value::String(address.to_string())];
        if let Some(start) = start_time {
            params.push(neo_primitives::codec::json::number_value(start as f64));
        } else if end_time.is_some() {
            params.push(neo_primitives::codec::json::number_value(0.0));
        }
        if let Some(end) = end_time {
            params.push(neo_primitives::codec::json::number_value(end as f64));
        }

        let result = self.rpc_send_async("getnep17transfers", params).await?;
        let obj = token_as_object(result, "getnep17transfers")?;
        RpcNep17Transfers::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets NEP-17 balances.
    pub async fn get_nep17_balances(
        &self,
        address: &str,
    ) -> Result<RpcNep17Balances, ClientRpcError> {
        let result = self
            .rpc_send_async("getnep17balances", vec![Value::String(address.to_string())])
            .await?;
        let obj = token_as_object(result, "getnep17balances")?;
        RpcNep17Balances::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets NEP-11 transfers.
    pub async fn get_nep11_transfers(
        &self,
        address: &str,
    ) -> Result<RpcNep11Transfers, ClientRpcError> {
        let result = self
            .rpc_send_async(
                "getnep11transfers",
                vec![Value::String(address.to_string())],
            )
            .await?;
        let obj = token_as_object(result, "getnep11transfers")?;
        RpcNep11Transfers::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets NEP-11 balances.
    pub async fn get_nep11_balances(
        &self,
        address: &str,
    ) -> Result<RpcNep11Balances, ClientRpcError> {
        let result = self
            .rpc_send_async("getnep11balances", vec![Value::String(address.to_string())])
            .await?;
        let obj = token_as_object(result, "getnep11balances")?;
        RpcNep11Balances::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets contract state by hash.
    pub async fn get_contract_state(&self, hash: &str) -> Result<RpcContractState, ClientRpcError> {
        let result = self
            .rpc_send_async("getcontractstate", vec![Value::String(hash.to_string())])
            .await?;
        let obj = token_as_object(result, "getcontractstate")?;
        RpcContractState::from_json(&obj)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets contract state by numeric contract ID.
    pub async fn get_contract_state_by_id(
        &self,
        id: i32,
    ) -> Result<RpcContractState, ClientRpcError> {
        let result = self
            .rpc_send_async(
                "getcontractstate",
                vec![neo_primitives::codec::json::number_value(f64::from(id))],
            )
            .await?;
        let obj = token_as_object(result, "getcontractstate")?;
        RpcContractState::from_json(&obj)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets NEP-11 properties.
    pub async fn get_nep11_properties(
        &self,
        nep11_contract: &str,
        token_id_hex: &str,
    ) -> Result<Map<String, Value>, ClientRpcError> {
        let params = vec![
            Value::String(nep11_contract.to_string()),
            Value::String(token_id_hex.to_string()),
        ];

        let result = self.rpc_send_async("getnep11properties", params).await?;
        token_as_object(result, "getnep11properties")
    }

    /// Retrieves a transaction by hash.
    pub async fn get_transaction(&self, hash: &str) -> Result<RpcTransaction, ClientRpcError> {
        let result = self
            .rpc_send_async(
                "getrawtransaction",
                vec![Value::String(hash.to_string()), Value::Bool(true)],
            )
            .await?;
        let obj = token_as_object(result, "getrawtransaction")?;
        RpcTransaction::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Retrieves the application log for a block or transaction hash.
    /// Matches C# `GetApplicationLogAsync`
    pub async fn get_application_log(
        &self,
        hash: &str,
    ) -> Result<RpcApplicationLog, ClientRpcError> {
        let result = self
            .rpc_send_async("getapplicationlog", vec![Value::String(hash.to_string())])
            .await?;
        let obj = token_as_object(result, "getapplicationlog")?;
        RpcApplicationLog::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Retrieves the application log for a block or transaction hash with trigger filtering.
    /// Matches C# `GetApplicationLogAsync` with trigger parameter
    pub async fn get_application_log_with_trigger(
        &self,
        hash: &str,
        trigger: &str,
    ) -> Result<RpcApplicationLog, ClientRpcError> {
        let params = vec![
            Value::String(hash.to_string()),
            Value::String(trigger.to_string()),
        ];
        let result = self.rpc_send_async("getapplicationlog", params).await?;
        let obj = token_as_object(result, "getapplicationlog")?;
        RpcApplicationLog::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Retrieves a transaction by hash as raw hex.
    /// Matches C# `GetRawTransactionHexAsync`
    pub async fn get_raw_transaction_hex(&self, hash: &str) -> Result<String, ClientRpcError> {
        let result = self
            .rpc_send_async("getrawtransaction", vec![Value::String(hash.to_string())])
            .await?;
        token_as_string(result, "getrawtransaction")
    }

    /// Calculates the network fee for a transaction.
    /// Matches C# `CalculateNetworkFeeAsync`
    pub async fn calculate_network_fee(&self, tx: &Transaction) -> Result<i64, ClientRpcError> {
        let base64 = serialize_to_base64(tx)?;
        let result = self
            .rpc_send_async("calculatenetworkfee", vec![Value::String(base64)])
            .await?;
        parse_i64_object_field(
            result,
            "calculatenetworkfee",
            "networkfee",
            "Missing networkfee in calculatenetworkfee result",
            "networkfee",
            "Invalid networkfee token type",
        )
    }

    /// Broadcasts a raw transaction.
    /// Returns the transaction hash on success (C# parity).
    pub async fn send_raw_transaction(&self, tx: &Transaction) -> Result<UInt256, ClientRpcError> {
        let base64 = serialize_to_base64(tx)?;
        let result = self
            .rpc_send_async("sendrawtransaction", vec![Value::String(base64)])
            .await?;
        parse_uint256_object_field(
            result,
            "sendrawtransaction",
            "hash",
            "Missing hash in sendrawtransaction",
            "Invalid tx hash",
        )
    }

    pub(super) const MAX_RPC_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

    pub(super) fn collect_bounded_chunk(
        bytes: &mut Vec<u8>,
        chunk: &[u8],
        max_bytes: usize,
    ) -> Result<(), ClientRpcError> {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ClientRpcError::with_code(
                -32603,
                format!("Failed to read response: body exceeds {max_bytes} byte limit"),
            ));
        }
        bytes.extend_from_slice(chunk);
        Ok(())
    }

    pub(super) async fn read_bounded_response_text(
        mut response: reqwest::Response,
        max_bytes: usize,
    ) -> Result<String, ClientRpcError> {
        if let Some(len) = response.content_length()
            && len > max_bytes as u64
        {
            return Err(ClientRpcError::with_code(
                -32603,
                format!("Failed to read response: content-length {len} exceeds {max_bytes} bytes"),
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            ClientRpcError::with_code(-32603, format!("Failed to read response: {e}"))
        })? {
            Self::collect_bounded_chunk(&mut bytes, &chunk, max_bytes)?;
        }
        String::from_utf8(bytes).map_err(|e| {
            ClientRpcError::with_code(-32603, format!("Invalid UTF-8 in response: {e}"))
        })
    }

    /// Broadcasts a block.
    /// Returns the block hash on success (C# parity).
    pub async fn submit_block(&self, block: &Block) -> Result<UInt256, ClientRpcError> {
        let base64 = serialize_to_base64(block)?;
        let result = self
            .rpc_send_async("submitblock", vec![Value::String(base64)])
            .await?;
        parse_uint256_object_field(
            result,
            "submitblock",
            "hash",
            "Missing hash in submitblock",
            "Invalid block hash",
        )
    }
}
