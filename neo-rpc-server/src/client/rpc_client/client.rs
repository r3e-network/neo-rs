// Copyright (C) 2015-2025 The Neo Project.
//
// rpc_client/client.rs file belongs to the neo project and is free
// software distributed under the MIT software license, see the
// accompanying file LICENSE in the main directory of the
// repository or http://www.opensource.org/licenses/mit-license.php
// for more details.
//
// Redistribution and use in source and binary forms with or without
// modifications are permitted.

use super::super::ClientRpcError;
use super::super::models::{
    RpcApplicationLog, RpcContractState, RpcInvokeResult, RpcNep11Balances, RpcNep11Transfers,
    RpcNep17Balances, RpcNep17Transfers, RpcPeers, RpcPlugin, RpcRawMemPool, RpcRequest,
    RpcResponse, RpcTransaction, RpcValidator, RpcVersion,
};
use crate::client::RpcError;
use crate::client::serialization;
use neo_cryptography::Base64;
use neo_primitives::UInt256;
use neo_primitives::codec::Serializable;
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Signer;
use neo_protocol::payloads::Transaction;
use neo_protocol::payloads::block::Block;
use num_bigint::BigInt;
use regex::Regex;
use reqwest::{Client, Url};
use serde_json::{Map, Value};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::builder::RpcClientBuilder;
use super::helpers::{
    parse_i64_object_field, parse_object_array_result, parse_plugins, parse_uint256_object_field,
    token_as_number, token_as_object, token_as_string,
};
use super::hooks::RpcRequestOutcome;
use super::{MAX_JSON_NESTING, RPC_NAME_REGEX, RpcClient, RpcClientHooks};
use crate::client::utility::cloned_token_array;

mod queries;
#[cfg(test)]
mod tests;

fn serialize_to_base64<T: Serializable>(value: &T) -> Result<String, ClientRpcError> {
    serialization::serializable_to_base64(value)
        .map_err(|err| ClientRpcError::with_code(-32603, format!("serialization failed: {err}")))
}

impl RpcClient {
    /// Creates a configurable builder for the RPC client.
    pub fn builder(url: Url) -> RpcClientBuilder {
        RpcClientBuilder::new(url)
    }

    /// Creates a new RPC client
    /// Matches C# constructor
    pub fn new(
        url: Url,
        rpc_user: Option<String>,
        rpc_pass: Option<String>,
        protocol_settings: Option<ProtocolSettings>,
    ) -> Result<Self, RpcError> {
        RpcClientBuilder::new(url)
            .with_optional_auth(rpc_user, rpc_pass)
            .protocol_settings(protocol_settings.unwrap_or_default())
            .build()
    }

    /// Creates a new RPC client with an existing HTTP client
    /// Matches C# constructor
    #[must_use]
    pub fn with_client(
        client: Client,
        url: Url,
        protocol_settings: Option<ProtocolSettings>,
    ) -> Self {
        Self::with_client_config(
            client,
            url,
            protocol_settings.unwrap_or_default(),
            RpcClientHooks::default(),
            super::DEFAULT_HTTP_TIMEOUT,
        )
    }

    /// Creates a new RPC client with an existing HTTP client and hook/timeout configuration.
    #[must_use]
    pub fn with_client_config(
        client: Client,
        url: Url,
        protocol_settings: ProtocolSettings,
        hooks: RpcClientHooks,
        timeout: Duration,
    ) -> Self {
        Self {
            base_address: url,
            http_client: client,
            protocol_settings: Arc::new(protocol_settings),
            request_timeout: timeout,
            hooks,
        }
    }

    /// Creates an RPC request
    /// Matches C# `AsRpcRequest`
    fn as_rpc_request(method: &str, params: Vec<Value>) -> RpcRequest {
        RpcRequest {
            id: neo_primitives::codec::json::number_value(1.0),
            json_rpc: "2.0".to_string(),
            method: method.to_string(),
            params,
        }
    }

    /// Processes an RPC response
    /// Matches C# `AsRpcResponse`
    fn as_rpc_response(content: &str, throw_on_error: bool) -> Result<RpcResponse, ClientRpcError> {
        let json = neo_primitives::codec::json::parse_strict_str(content, MAX_JSON_NESTING)
            .map_err(|e| ClientRpcError::with_code(-32700, format!("Parse error: {e}")))?;
        let Value::Object(response_obj) = json else {
            return Err(ClientRpcError::with_code(
                -32700,
                "Invalid response format".to_string(),
            ));
        };

        let mut response = RpcResponse::from_json(&response_obj)
            .map_err(|e| ClientRpcError::with_code(-32700, format!("Invalid response: {e}")))?;

        response.raw_response = Some(content.to_string());

        if let Some(ref error) = response.error
            && throw_on_error
        {
            return Err(ClientRpcError::with_code(error.code, error.message.clone()));
        }

        Ok(response)
    }

    /// Sends a synchronous RPC request
    /// Matches C# Send
    pub fn send(
        &self,
        request: RpcRequest,
        throw_on_error: bool,
    ) -> Result<RpcResponse, ClientRpcError> {
        crate::client::runtime_bridge::block_on_send(self.send_async(request, throw_on_error))
            .map_err(|error| ClientRpcError::with_code(-32603, error.to_string()))?
    }

    /// Sends an asynchronous RPC request
    /// Matches C# `SendAsync`
    pub async fn send_async(
        &self,
        request: RpcRequest,
        throw_on_error: bool,
    ) -> Result<RpcResponse, ClientRpcError> {
        let method = request.method.clone();
        let start = Instant::now();

        let result: Result<RpcResponse, ClientRpcError> = async {
            let request_json = serde_json::to_string(&Value::Object(request.to_json()))
                .map_err(|e| ClientRpcError::with_code(-32603, e.to_string()))?;

            let response = self
                .http_client
                .post(self.base_address.clone())
                .header("Content-Type", "application/json")
                .body(request_json)
                .send()
                .await
                .map_err(|e| ClientRpcError::with_code(-32603, format!("HTTP error: {e}")))?;

            let content =
                Self::read_bounded_response_text(response, Self::MAX_RPC_RESPONSE_BYTES).await?;

            Self::as_rpc_response(&content, throw_on_error)
        }
        .await;

        let elapsed = start.elapsed();
        match &result {
            Ok(response) => {
                let error_code = response.error.as_ref().map(|e| e.code);
                self.hooks.notify(RpcRequestOutcome {
                    method,
                    elapsed,
                    success: error_code.is_none(),
                    timeout: self.request_timeout,
                    error_code,
                });
            }
            Err(err) => self.hooks.notify(RpcRequestOutcome {
                method,
                elapsed,
                success: false,
                timeout: self.request_timeout,
                error_code: Some(err.code()),
            }),
        }

        result
    }

    /// Sends an RPC request and returns the result
    /// Matches C# `RpcSend`
    pub fn rpc_send(&self, method: &str, params: Vec<Value>) -> Result<Value, ClientRpcError> {
        let request = Self::as_rpc_request(method, params);
        let response = self.send(request, true)?;
        response
            .result
            .ok_or_else(|| ClientRpcError::with_code(-32603, "No result returned".to_string()))
    }

    /// Sends an async RPC request and returns the result
    /// Matches C# `RpcSendAsync`
    pub async fn rpc_send_async(
        &self,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Value, ClientRpcError> {
        let request = Self::as_rpc_request(method, params);
        let response = self.send_async(request, true).await?;
        response
            .result
            .ok_or_else(|| ClientRpcError::with_code(-32603, "No result returned".to_string()))
    }

    /// Gets the RPC method name from a function name
    /// Matches C# `GetRpcName`
    pub fn get_rpc_name(method_name: &str) -> String {
        let regex =
            RPC_NAME_REGEX.get_or_init(|| Regex::new(r"^(.*?)(Hex|Both)?(Async)?$").unwrap());

        regex.replace(method_name, "$1").to_lowercase()
    }

    /// Returns a list of plugins loaded by the node (matches `listplugins`).
    pub async fn get_plugins(&self) -> Result<Vec<RpcPlugin>, ClientRpcError> {
        let result = self.rpc_send_async("listplugins", vec![]).await?;
        parse_plugins(&result)
    }

    // Blockchain methods

    /// Returns the hash of the tallest block in the main chain
    /// Matches C# `GetBestBlockHashAsync`
    pub async fn get_best_block_hash(&self) -> Result<String, ClientRpcError> {
        let result = self.rpc_send_async("getbestblockhash", vec![]).await?;
        token_as_string(result, "getbestblockhash")
    }

    /// Internal helper for sending requests by hash or index
    /// Matches C# `RpcSendByHashOrIndexAsync`
    async fn rpc_send_by_hash_or_index(
        &self,
        rpc_name: &str,
        hash_or_index: &str,
        arguments: Vec<Value>,
    ) -> Result<Value, ClientRpcError> {
        let mut params = vec![];

        if let Ok(index) = hash_or_index.trim().parse::<i32>() {
            params.push(neo_primitives::codec::json::number_value(f64::from(index)));
        } else {
            params.push(Value::String(hash_or_index.to_string()));
        }

        params.extend(arguments);
        self.rpc_send_async(rpc_name, params).await
    }

    /// Invokes a VM script without affecting blockchain state.
    pub async fn invoke_script(&self, script: &[u8]) -> Result<RpcInvokeResult, ClientRpcError> {
        self.invoke_script_with_signers(script, &[]).await
    }

    /// Invokes a VM script with optional signer context.
    pub async fn invoke_script_with_signers(
        &self,
        script: &[u8],
        signers: &[Signer],
    ) -> Result<RpcInvokeResult, ClientRpcError> {
        let mut parameters = Vec::with_capacity(2);
        parameters.push(Value::String(Base64::encode(script)));

        if !signers.is_empty() {
            let signer_tokens: Vec<Value> = signers
                .iter()
                .map(|signer| {
                    Value::Object(crate::client::utility::signer_to_json(
                        signer,
                        &self.protocol_settings,
                    ))
                })
                .collect();
            parameters.push(cloned_token_array(&signer_tokens));
        }

        let result = self.rpc_send_async("invokescript", parameters).await?;
        let obj = token_as_object(result, "invokescript")?;
        RpcInvokeResult::from_json(&obj)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Invokes a function on a contract.
    pub async fn invoke_function(
        &self,
        contract_hash: &str,
        operation: &str,
        params: &[Value],
    ) -> Result<RpcInvokeResult, ClientRpcError> {
        let result = self
            .rpc_send_async(
                "invokefunction",
                vec![
                    Value::String(contract_hash.to_string()),
                    Value::String(operation.to_string()),
                    cloned_token_array(params),
                ],
            )
            .await?;
        let obj = token_as_object(result, "invokefunction")?;
        RpcInvokeResult::from_json(&obj)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets a block by hash or index (verbose).
    ///
    /// This matches the default behaviour of the C# client where `verbose = true`.
    pub async fn get_block(&self, hash_or_index: &str) -> Result<Value, ClientRpcError> {
        self.get_block_with_verbosity(hash_or_index, true).await
    }

    /// Gets a block by hash or index with explicit verbosity control.
    ///
    /// - `verbose = true` returns a JSON block object
    /// - `verbose = false` returns a raw hex string
    pub async fn get_block_with_verbosity(
        &self,
        hash_or_index: &str,
        verbose: bool,
    ) -> Result<Value, ClientRpcError> {
        let params = if verbose {
            vec![Value::Bool(true)]
        } else {
            Vec::new()
        };
        self.rpc_send_by_hash_or_index("getblock", hash_or_index, params)
            .await
    }

    /// Gets a raw block (hex) by hash or index.
    pub async fn get_block_hex(&self, hash_or_index: &str) -> Result<String, ClientRpcError> {
        let result = self.get_block_with_verbosity(hash_or_index, false).await?;
        token_as_string(result, "getblock")
    }

    /// Gets a block count
    /// Matches C# `GetBlockCountAsync`
    pub async fn get_block_count(&self) -> Result<u32, ClientRpcError> {
        let result = self.rpc_send_async("getblockcount", vec![]).await?;
        token_as_number(result, "getblockcount").map(|n| n as u32)
    }

    /// Gets a block hash by index.
    /// Matches C# `GetBlockHashAsync`
    pub async fn get_block_hash(&self, index: u32) -> Result<String, ClientRpcError> {
        let result = self
            .rpc_send_async(
                "getblockhash",
                vec![neo_primitives::codec::json::number_value(f64::from(index))],
            )
            .await?;
        token_as_string(result, "getblockhash")
    }

    /// Gets a block header count.
    /// Matches C# `GetBlockHeaderCountAsync`
    pub async fn get_block_header_count(&self) -> Result<u32, ClientRpcError> {
        let result = self.rpc_send_async("getblockheadercount", vec![]).await?;
        token_as_number(result, "getblockheadercount").map(|n| n as u32)
    }

    /// Gets the system fee amount for a block.
    pub async fn get_block_sys_fee(&self, height: u32) -> Result<BigInt, ClientRpcError> {
        let result = self
            .rpc_send_async(
                "getblocksysfee",
                vec![neo_primitives::codec::json::number_value(f64::from(height))],
            )
            .await?;
        match result {
            Value::String(value) => BigInt::from_str(&value).map_err(|_| {
                ClientRpcError::with_code(-32603, format!("Invalid sysfee value: {value}"))
            }),
            Value::Number(value) => value
                .as_i64()
                .or_else(|| value.as_f64().map(|v| v as i64))
                .map(BigInt::from)
                .ok_or_else(|| {
                    ClientRpcError::with_code(-32603, "getblocksysfee returned invalid token")
                }),
            _ => Err(ClientRpcError::with_code(
                -32603,
                "getblocksysfee returned invalid token",
            )),
        }
    }

    /// Gets a block by hash or index (verbose)
    pub async fn get_block_verbose(
        &self,
        hash_or_index: &str,
    ) -> Result<super::super::models::RpcBlock, ClientRpcError> {
        let result = self.get_block(hash_or_index).await?;
        let obj = token_as_object(result, "getblock")?;
        super::super::models::RpcBlock::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Gets a block header by hash or index (verbose).
    pub async fn get_block_header(&self, hash_or_index: &str) -> Result<Value, ClientRpcError> {
        self.rpc_send_by_hash_or_index("getblockheader", hash_or_index, vec![Value::Bool(true)])
            .await
    }

    /// Gets a raw block header (hex) by hash or index.
    pub async fn get_block_header_hex(
        &self,
        hash_or_index: &str,
    ) -> Result<String, ClientRpcError> {
        let result = self
            .rpc_send_by_hash_or_index("getblockheader", hash_or_index, Vec::new())
            .await?;
        token_as_string(result, "getblockheader")
    }

    /// Gets a block header by hash or index (verbose)
    pub async fn get_block_header_verbose(
        &self,
        hash_or_index: &str,
    ) -> Result<super::super::models::RpcBlockHeader, ClientRpcError> {
        let result = self.get_block_header(hash_or_index).await?;
        let obj = token_as_object(result, "getblockheader")?;
        super::super::models::RpcBlockHeader::from_json(&obj, &self.protocol_settings)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Obtains the number of connections for the node.
    /// Matches C# `GetConnectionCountAsync`
    pub async fn get_connection_count(&self) -> Result<u32, ClientRpcError> {
        let result = self.rpc_send_async("getconnectioncount", vec![]).await?;
        token_as_number(result, "getconnectioncount").map(|n| n as u32)
    }

    /// Returns the currently connected peers.
    /// Matches C# `GetPeersAsync`
    pub async fn get_peers(&self) -> Result<RpcPeers, ClientRpcError> {
        let result = self.rpc_send_async("getpeers", vec![]).await?;
        let obj = token_as_object(result, "getpeers")?;
        RpcPeers::from_json(&obj).map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Returns the node version details.
    /// Matches C# `GetVersionAsync`
    pub async fn get_version(&self) -> Result<RpcVersion, ClientRpcError> {
        let result = self.rpc_send_async("getversion", vec![]).await?;
        let obj = token_as_object(result, "getversion")?;
        RpcVersion::from_json(&obj)
            .map_err(|err| ClientRpcError::with_code(-32603, err.to_string()))
    }

    /// Returns the current committee members.
    /// Matches C# `GetCommitteeAsync`
    pub async fn get_committee(&self) -> Result<Vec<String>, ClientRpcError> {
        let result = self.rpc_send_async("getcommittee", vec![]).await?;
        let array = result
            .as_array()
            .ok_or_else(|| ClientRpcError::with_code(-32603, "getcommittee returned non-array"))?;
        let mut members = Vec::with_capacity(array.len());
        for token in array.iter() {
            if token.is_null() {
                return Err(ClientRpcError::with_code(
                    -32603,
                    "getcommittee returned null entry",
                ));
            }
            let key = token.as_str().map(str::to_owned).ok_or_else(|| {
                ClientRpcError::with_code(-32603, "getcommittee returned non-string")
            })?;
            members.push(key);
        }
        Ok(members)
    }

    /// Returns the next block validators.
    /// Matches C# `GetNextBlockValidatorsAsync`
    pub async fn get_next_block_validators(&self) -> Result<Vec<RpcValidator>, ClientRpcError> {
        let result = self
            .rpc_send_async("getnextblockvalidators", vec![])
            .await?;
        parse_object_array_result(
            &result,
            "getnextblockvalidators returned non-array",
            "getnextblockvalidators returned null entry",
            "getnextblockvalidators returned non-object",
            RpcValidator::from_json,
        )
    }

    /// Gets a storage item by contract hash and key.
    /// Matches C# `GetStorageAsync`
    pub async fn get_storage(&self, hash: &str, key: &str) -> Result<String, ClientRpcError> {
        let result = self
            .rpc_send_by_hash_or_index("getstorage", hash, vec![Value::String(key.to_string())])
            .await?;
        token_as_string(result, "getstorage")
    }

    /// Gets a storage item by numeric contract ID and key.
    pub async fn get_storage_by_id(&self, id: i32, key: &str) -> Result<String, ClientRpcError> {
        let result = self
            .rpc_send_async(
                "getstorage",
                vec![
                    neo_primitives::codec::json::number_value(f64::from(id)),
                    Value::String(key.to_string()),
                ],
            )
            .await?;
        token_as_string(result, "getstorage")
    }
}
