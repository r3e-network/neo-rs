//! Blockchain RPC endpoints (`RpcServer.Blockchain.cs`).

use crate::model::block_hash_or_index::BlockHashOrIndex as RpcBlockHashOrIndex;
use crate::model::contract_name_or_hash_or_id::ContractNameOrHashOrId;
use crate::model::parse_identifier;
use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    decode_base64_text, expect_hex_hash_param, expect_u32_param, internal_error, invalid_params,
    serialize_to_base64,
};
use crate::rpc_server::{RpcHandler, RpcServer};
use neo_cryptography::Base64;
use neo_cryptography::Hex;
use neo_execution::contract_state::{ContractState, NefFile};
use neo_primitives::CallFlags;
use neo_execution::native::{
    contract_management::ContractManagement,
    ledger_contract::{HashOrIndex, LedgerContract},
};
use neo_primitives::codec::Serializable;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::payloads::{block::Block, header::Header};
use neo_storage::StorageKey;
use neo_storage::persistence::{ReadOnlyStore, SeekDirection, StoreCache};
use neo_wallets::helper::Helper as WalletHelper;
use num_traits::ToPrimitive;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::io::Write;
use std::str::FromStr;
use std::sync::Arc;

/// RPC handler provider for blockchain state and chain-query methods.
#[derive(Debug)]
pub struct RpcServerBlockchain;

impl RpcServerBlockchain {
    /// Registers the blockchain JSON-RPC handlers.
    pub fn register_handlers() -> Vec<RpcHandler> {
        let mut handlers = super::rpc_handlers![
            "getbestblockhash" => Self::get_best_block_hash,
            "getblockcount" => Self::get_block_count,
            "getblockheadercount" => Self::get_block_header_count,
            "getblockhash" => Self::get_block_hash,
            "getblock" => Self::get_block,
            "getblockheader" => Self::get_block_header,
            "getrawmempool" => Self::get_raw_mem_pool,
            "getrawtransaction" => Self::get_raw_transaction,
            "getcontractstate" => Self::get_contract_state,
            "getstorage" => Self::get_storage,
            "findstorage" => Self::find_storage,
            "getnativecontracts" => Self::get_native_contracts,
            "getnextblockvalidators" => Self::get_next_block_validators,
            "getcandidates" => Self::get_candidates,
            "gettransactionheight" => Self::get_transaction_height,
            "getcommittee" => Self::get_committee,
        ];
        for handler in &mut handlers {
            let name = handler.descriptor().name.as_str();
            let raw: Option<Arc<crate::rpc_server::RpcRawCallback>> = match name {
                "getbestblockhash" => Some(Arc::new(Self::get_best_block_hash_raw)),
                "getblockcount" => Some(Arc::new(Self::get_block_count_raw)),
                "getblockheadercount" => Some(Arc::new(Self::get_block_header_count_raw)),
                "getblockhash" => Some(Arc::new(Self::get_block_hash_raw)),
                "getblock" => Some(Arc::new(Self::get_block_raw)),
                "getblockheader" => Some(Arc::new(Self::get_block_header_raw)),
                "getrawtransaction" => Some(Arc::new(Self::get_raw_transaction_raw)),
                "gettransactionheight" => Some(Arc::new(Self::get_transaction_height_raw)),
                _ => None,
            };
            let inline_safe = matches!(
                name,
                "getbestblockhash"
                    | "getblockcount"
                    | "getblockheadercount"
                    | "getblockhash"
                    | "getrawmempool"
            );
            if raw.is_some() || inline_safe {
                let mut current = std::mem::replace(
                    handler,
                    RpcHandler::new(handler.descriptor().clone(), handler.callback()),
                );
                if let Some(raw_cb) = raw {
                    current = current.with_raw_callback(raw_cb);
                }
                if inline_safe {
                    current = current.with_inline_safe();
                }
                *handler = current;
            }
        }
        handlers
    }

    fn best_block_hash_val(server: &RpcServer) -> Result<UInt256, RpcError> {
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        ledger.current_hash(&store).map_err(internal_error)
    }

    fn get_best_block_hash(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Ok(Value::String(
            Self::best_block_hash_val(server)?.to_string(),
        ))
    }

    fn get_best_block_hash_raw(server: &RpcServer, _params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(json_display_string(&Self::best_block_hash_val(server)?))
    }

    fn block_count_val(server: &RpcServer) -> Result<u32, RpcError> {
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        Ok(ledger
            .current_index(&store)
            .map_err(internal_error)?
            .saturating_add(1))
    }

    fn get_block_count(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Ok(json!(Self::block_count_val(server)?))
    }

    fn get_block_count_raw(server: &RpcServer, _params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(json_u32(Self::block_count_val(server)?))
    }

    fn block_header_count_val(server: &RpcServer) -> Result<u32, RpcError> {
        let system = server.system();
        let header_cache = system.context().header_cache();
        let cache_height = header_cache.last().map(|header| header.index());
        let base_height = if let Some(index) = cache_height {
            index
        } else {
            let store = system.store_cache();
            let ledger = LedgerContract::new();
            ledger.current_index(&store).map_err(internal_error)?
        };
        Ok(base_height.saturating_add(1))
    }

    fn get_block_header_count(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Ok(json!(Self::block_header_count_val(server)?))
    }

    fn get_block_header_count_raw(
        server: &RpcServer,
        _params: &[Value],
    ) -> Result<Vec<u8>, RpcError> {
        Ok(json_u32(Self::block_header_count_val(server)?))
    }

    fn block_hash_val(server: &RpcServer, params: &[Value]) -> Result<UInt256, RpcError> {
        let height = expect_u32_param(params, 0, "getblockhash")?;
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        let current = ledger.current_index(&store).map_err(internal_error)?;
        if height > current {
            return Err(RpcError::unknown_height());
        }

        ledger
            .get_block_hash_by_index(&store, height)
            .map_err(internal_error)?
            .ok_or_else(RpcError::unknown_block)
    }

    fn get_block_hash(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Ok(Value::String(
            Self::block_hash_val(server, params)?.to_string(),
        ))
    }

    fn get_block_hash_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(json_display_string(&Self::block_hash_val(server, params)?))
    }

    fn get_block(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let _span = tracing::info_span!("rpc_get_block").entered();
        let identifier = Self::parse_block_identifier(params, "getblock")?;
        let verbose = Self::parse_verbose(params.get(1))?;
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        let block = Self::fetch_payload_block(&ledger, &store, &identifier)?;
        if verbose {
            let current_index = ledger.current_index(&store).map_err(internal_error)?;
            let next_hash = ledger
                .get_block_hash_by_index(&store, block.header.index().saturating_add(1))
                .map_err(internal_error)?;
            return Ok(Self::block_to_json(
                server,
                &block,
                current_index,
                next_hash,
            ));
        }

        Ok(Value::String(serialize_to_base64(&block)?))
    }

    fn get_block_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let _span = tracing::info_span!("rpc_get_block").entered();
        let identifier = Self::parse_block_identifier(params, "getblock")?;
        let verbose = Self::parse_verbose(params.get(1))?;
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        let block = Self::fetch_payload_block(&ledger, &store, &identifier)?;
        if !verbose {
            return Ok(json_base64_string(&serialize_to_base64(&block)?));
        }
        let current_index = ledger.current_index(&store).map_err(internal_error)?;
        let next_hash = ledger
            .get_block_hash_by_index(&store, block.header.index().saturating_add(1))
            .map_err(internal_error)?;
        let system = server.system();
        let settings = system.settings();
        let hash = block.header.hash();
        let next_consensus =
            WalletHelper::to_address(block.header.next_consensus(), settings.address_version);
        let transactions: Vec<Value> = block
            .transactions
            .iter()
            .map(|tx| tx.to_json(settings))
            .collect();
        let payload = RpcBlockFields {
            header: RpcHeaderFields::new(
                &block.header,
                &hash,
                block.size(),
                next_consensus,
                current_index,
                next_hash.as_ref(),
            ),
            tx: transactions,
        };
        serde_json::to_vec(&payload).map_err(internal_error)
    }

    fn get_block_header(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let identifier = Self::parse_block_identifier(params, "getblockheader")?;
        let verbose = Self::parse_verbose(params.get(1))?;
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        let header = Self::fetch_header(&ledger, &store, &identifier)?;
        if verbose {
            let current_index = ledger.current_index(&store).map_err(internal_error)?;
            let next_hash = ledger
                .get_block_hash_by_index(&store, header.index().saturating_add(1))
                .map_err(internal_error)?;
            return Ok(Self::header_to_json(
                server,
                &header,
                current_index,
                next_hash,
            ));
        }

        Ok(Value::String(serialize_to_base64(&header)?))
    }

    fn get_block_header_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let identifier = Self::parse_block_identifier(params, "getblockheader")?;
        let verbose = Self::parse_verbose(params.get(1))?;
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        let header = Self::fetch_header(&ledger, &store, &identifier)?;
        if !verbose {
            return Ok(json_base64_string(&serialize_to_base64(&header)?));
        }
        let current_index = ledger.current_index(&store).map_err(internal_error)?;
        let next_hash = ledger
            .get_block_hash_by_index(&store, header.index().saturating_add(1))
            .map_err(internal_error)?;
        let hash = header.hash();
        let next_consensus = WalletHelper::to_address(
            header.next_consensus(),
            server.system().settings().address_version,
        );
        let payload = RpcHeaderFields::new(
            &header,
            &hash,
            header.size(),
            next_consensus,
            current_index,
            next_hash.as_ref(),
        );
        serde_json::to_vec(&payload).map_err(internal_error)
    }

    fn get_raw_mem_pool(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let include_unverified = match params.first() {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(Value::Number(number)) => match number.as_u64() {
                Some(0) => false,
                Some(1) => true,
                _ => return Err(invalid_params("shouldGetUnverified must be a boolean")),
            },
            _ => return Err(invalid_params("shouldGetUnverified must be a boolean")),
        };

        let pool_arc = server.system().context().memory_pool_handle();
        let pool = pool_arc.lock();
        if !include_unverified {
            let hashes: Vec<Value> = pool
                .verified_hashes()
                .into_iter()
                .map(|hash| Value::String(hash.to_string()))
                .collect();
            return Ok(Value::Array(hashes));
        }

        let verified = pool.verified_hashes();
        let unverified = pool.unverified_hashes();

        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        let height = ledger.current_index(&store).map_err(internal_error)?;
        let verified_hashes: Vec<Value> = verified
            .into_iter()
            .map(|hash| Value::String(hash.to_string()))
            .collect();
        let unverified_hashes: Vec<Value> = unverified
            .into_iter()
            .map(|hash| Value::String(hash.to_string()))
            .collect();

        Ok(json!({
            "height": height,
            "verified": verified_hashes,
            "unverified": unverified_hashes,
        }))
    }

    fn get_raw_transaction_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let verbose = Self::parse_verbose(params.get(1))?;
        if !verbose {
            let _span = tracing::info_span!("rpc_get_raw_transaction").entered();
            let hash = expect_hex_hash_param(params, 0, "getrawtransaction")?;
            let system = server.system();
            let pool_arc = system.context().memory_pool_handle();
            if let Some(tx) = pool_arc.lock().try_get(&hash) {
                return Ok(json_base64_string(&serialize_to_base64(tx.as_ref())?));
            }
            let store = system.store_cache();
            let ledger = LedgerContract::new();
            let state = ledger
                .get_transaction_state(&store, &hash)
                .map_err(internal_error)?
                .ok_or_else(RpcError::unknown_transaction)?;
            return Ok(json_base64_string(&serialize_to_base64(
                state.transaction(),
            )?));
        }
        serde_json::to_vec(&Self::get_raw_transaction(server, params)?).map_err(internal_error)
    }

    fn get_raw_transaction(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let _span = tracing::info_span!("rpc_get_raw_transaction").entered();
        let hash = expect_hex_hash_param(params, 0, "getrawtransaction")?;
        let verbose = Self::parse_verbose(params.get(1))?;
        let system = server.system();

        let pool_arc = system.context().memory_pool_handle();
        let tx_from_pool = pool_arc.lock().try_get(&hash);

        if !verbose && let Some(tx) = tx_from_pool {
            return Ok(Value::String(serialize_to_base64(tx.as_ref())?));
        }

        let store = system.store_cache();
        let ledger = LedgerContract::new();
        let state = ledger
            .get_transaction_state(&store, &hash)
            .map_err(internal_error)?;

        // Convert Arc<Transaction> to Transaction for uniform handling
        let transaction = tx_from_pool
            .map(|arc| (*arc).clone())
            .or_else(|| state.as_ref().map(|s| s.transaction().clone()));
        let tx = transaction.ok_or_else(RpcError::unknown_transaction)?;

        if !verbose {
            return Ok(Value::String(serialize_to_base64(&tx)?));
        }

        let mut json = tx.to_json(system.settings());
        if let (Value::Object(obj), Some(state)) = (&mut json, state) {
            let block_index = state.block_index();
            let current_index = ledger.current_index(&store).map_err(internal_error)?;
            let confirmations = current_index.saturating_sub(block_index).saturating_add(1);
            obj.insert("confirmations".to_string(), json!(confirmations));

            if let Some(block_hash) = ledger
                .get_block_hash_by_index(&store, block_index)
                .map_err(internal_error)?
            {
                obj.insert(
                    "blockhash".to_string(),
                    Value::String(block_hash.to_string()),
                );

                if let Some(trimmed) = ledger
                    .get_trimmed_block(&store, &block_hash)
                    .map_err(internal_error)?
                {
                    obj.insert("blocktime".to_string(), json!(trimmed.header.timestamp()));
                }
            }
        }

        Ok(json)
    }

    fn get_contract_state(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let identifier = Self::parse_contract_identifier(params, "getcontractstate")?;
        let store = server.system().store_cache();
        let contract = Self::load_contract_state(&store, &identifier)?
            .ok_or_else(RpcError::unknown_contract)?;
        Ok(contract_state_to_json(&contract))
    }

    fn get_storage(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let identifier = Self::parse_contract_identifier(params, "getstorage")?;
        let key = params
            .get(1)
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_params("getstorage requires Base64 key parameter"))?;
        let key_bytes = decode_base64_text(key, format!("invalid Base64 storage key: {key}"))?;

        let store = server.system().store_cache();
        let contract_id = Self::resolve_contract_id(&store, &identifier)?;
        let storage_key = StorageKey::new(contract_id, key_bytes);
        let value = store
            .get(&storage_key)
            .ok_or_else(RpcError::unknown_storage_item)?;
        Ok(Value::String(Base64::encode(&*value.value_bytes())))
    }

    fn find_storage(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let identifier = Self::parse_contract_identifier(params, "findstorage")?;
        let prefix = params
            .get(1)
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_params("findstorage requires Base64 prefix parameter"))?;
        let prefix_bytes =
            decode_base64_text(prefix, format!("invalid Base64 storage prefix: {prefix}"))?;
        let start = match params.get(2) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(s)) => {
                decode_base64_text(s, format!("invalid Base64 start key: {s}"))?
            }
            _ => return Err(invalid_params("Invalid 'start': expected Base64 string")),
        };
        if !start.is_empty() && !start.starts_with(&prefix_bytes) {
            return Err(invalid_params(
                "Invalid 'start': must start with the given prefix",
            ));
        }

        let snapshot = server.system().store().snapshot();
        let snapshot_cache = StoreCache::new_from_snapshot(Arc::clone(&snapshot));
        let contract_id = Self::resolve_contract_id(&snapshot_cache, &identifier)?;
        let prefix_key = StorageKey::new(contract_id, prefix_bytes);
        let start_key = (!start.is_empty()).then(|| StorageKey::new(contract_id, start.clone()));
        let page_size = server.settings().find_storage_page_size;
        let mut entries = snapshot_cache.seek_limited(
            Some(&prefix_key),
            start_key.as_ref(),
            SeekDirection::Forward,
            page_size.saturating_add(1),
        );
        let truncated = entries.len() > page_size;
        if truncated {
            entries.truncate(page_size);
        }

        let mut results = Vec::with_capacity(entries.len());
        let mut last_key = (!start.is_empty()).then_some(start);
        for (key, value) in entries {
            let suffix = key.suffix();
            results.push(json!({
                "key": Base64::encode(suffix),
                "value": Base64::encode(&*value.value_bytes()),
            }));
            last_key = Some(suffix.to_vec());
        }

        Ok(json!({
            "truncated": truncated,
            "next": last_key.as_deref().map(Base64::encode).unwrap_or_default(),
            "results": results,
        }))
    }

    fn get_native_contracts(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let system = server.system();
        let store = system.store_cache();

        let registry = neo_execution::native::composition::standard_registry();
        let mut contract_states = Vec::new();

        for contract in registry.contracts() {
            if let Some(state) =
                ContractManagement::get_contract_from_store_cache(&store, &contract.hash())
                    .map_err(internal_error)?
            {
                contract_states.push(state);
            }
        }

        contract_states.sort_by_key(|state| std::cmp::Reverse(state.id));

        Ok(Value::Array(
            contract_states.iter().map(contract_state_to_json).collect(),
        ))
    }

    fn get_next_block_validators(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let system = server.system();
        let settings = system.settings();
        let store = system.store_cache();
        let snapshot = store.data_cache().clone();
        let neo = neo_execution::native::neo_token::NeoToken::new();
        let validators = neo
            .get_next_block_validators_snapshot(
                &snapshot,
                settings.validators_count as usize,
                settings,
            )
            .map_err(internal_error)?;
        let mut result = Vec::with_capacity(validators.len());
        for point in validators {
            let votes = neo
                .get_candidate_vote_snapshot(&snapshot, &point)
                .map_err(internal_error)?;
            let votes_i32 = votes
                .to_i32()
                .ok_or_else(|| internal_error("Validator vote count exceeds i32 range"))?;
            result.push(json!({
                "publickey": Hex::encode(point.as_bytes()),
                "votes": votes_i32,
            }));
        }
        Ok(Value::Array(result))
    }

    fn get_candidates(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let system = server.system();
        let settings = system.settings();
        let store = system.store_cache();
        let snapshot = store.data_cache().clone();
        let neo = neo_execution::native::neo_token::NeoToken::new();
        let candidates = neo
            .get_candidates_snapshot(&snapshot)
            .map_err(|_| RpcError::internal_server_error().with_data("Can't get candidates."))?;
        let validators = neo
            .get_next_block_validators_snapshot(
                &snapshot,
                settings.validators_count as usize,
                settings,
            )
            .map_err(|_| {
                RpcError::internal_server_error().with_data("Can't get next block validators.")
            })?;
        let result: Vec<Value> = candidates
            .iter()
            .map(|(point, votes)| {
                let active = validators.iter().any(|validator| validator == point);
                json!({
                    "publickey": Hex::encode(point.as_bytes()),
                    "votes": votes.to_string(),
                    "active": active,
                })
            })
            .collect();
        Ok(Value::Array(result))
    }

    fn transaction_height_val(server: &RpcServer, params: &[Value]) -> Result<u32, RpcError> {
        let hash = expect_hex_hash_param(params, 0, "gettransactionheight")?;
        let store = server.system().store_cache();
        let ledger = LedgerContract::new();
        let state = ledger
            .get_transaction_state(&store, &hash)
            .map_err(internal_error)?
            .ok_or_else(RpcError::unknown_transaction)?;
        Ok(state.block_index())
    }

    fn get_transaction_height(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Ok(json!(Self::transaction_height_val(server, params)?))
    }

    fn get_transaction_height_raw(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Vec<u8>, RpcError> {
        Ok(json_u32(Self::transaction_height_val(server, params)?))
    }

    fn get_committee(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let store = server.system().store_cache();
        let snapshot = store.data_cache();
        let neo = neo_execution::native::neo_token::NeoToken::new();
        let mut committee = neo.committee_from_snapshot(snapshot).ok_or_else(|| {
            RpcError::internal_server_error().with_data("committee not available")
        })?;
        // C# `NeoToken.GetCommittee(snapshot)` returns members sorted ascending by ECPoint.
        committee.sort();
        let members: Vec<Value> = committee
            .iter()
            .map(|point| Value::String(Hex::encode(point.as_bytes())))
            .collect();
        Ok(Value::Array(members))
    }

    fn parse_block_identifier(
        params: &[Value],
        method: &str,
    ) -> Result<RpcBlockHashOrIndex, RpcError> {
        parse_identifier(
            params,
            method,
            "block hash or index",
            "index",
            |value| {
                u32::try_from(value)
                    .ok()
                    .map(RpcBlockHashOrIndex::from_index)
            },
            RpcBlockHashOrIndex::try_parse,
        )
    }

    fn parse_verbose(arg: Option<&Value>) -> Result<bool, RpcError> {
        match arg {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(value)) => Ok(*value),
            Some(Value::Number(number)) => number
                .as_f64()
                .map(|v| v != 0.0)
                .ok_or_else(|| invalid_params("verbose flag must be a boolean or number")),
            Some(Value::String(text)) if text.eq_ignore_ascii_case("true") => Ok(true),
            Some(Value::String(text)) if text.eq_ignore_ascii_case("false") => Ok(false),
            _ => Err(invalid_params("verbose flag must be a boolean")),
        }
    }

    fn fetch_header(
        ledger: &LedgerContract,
        store: &neo_storage::persistence::StoreCache,
        identifier: &RpcBlockHashOrIndex,
    ) -> Result<Header, RpcError> {
        let hash = match identifier {
            RpcBlockHashOrIndex::Hash(hash) => *hash,
            RpcBlockHashOrIndex::Index(index) => ledger
                .get_block_hash_by_index(store, *index)
                .map_err(internal_error)?
                .ok_or_else(RpcError::unknown_block)?,
        };
        ledger
            .get_trimmed_block(store, &hash)
            .map_err(internal_error)?
            .map(|trimmed| trimmed.header)
            .ok_or_else(RpcError::unknown_block)
    }

    fn fetch_payload_block(
        ledger: &LedgerContract,
        store: &neo_storage::persistence::StoreCache,
        identifier: &RpcBlockHashOrIndex,
    ) -> Result<Block, RpcError> {
        let selector = match identifier {
            RpcBlockHashOrIndex::Index(index) => HashOrIndex::Index(*index),
            RpcBlockHashOrIndex::Hash(hash) => HashOrIndex::Hash(*hash),
        };

        let ledger_block = ledger
            .get_block(store, selector)
            .map_err(internal_error)?
            .ok_or_else(RpcError::unknown_block)?;
        Ok(ledger_block)
    }

    fn block_to_json(
        server: &RpcServer,
        block: &Block,
        current_index: u32,
        next_hash: Option<UInt256>,
    ) -> Value {
        let mut json = Self::header_fields_to_map(server, &block.header, current_index, next_hash);
        json.insert("size".to_string(), json!(block.size()));
        let system = server.system();
        let settings = system.settings();
        let transactions: Vec<Value> = block
            .transactions
            .iter()
            .map(|tx| tx.to_json(settings))
            .collect();
        json.insert("tx".to_string(), Value::Array(transactions));
        Value::Object(json)
    }

    fn header_to_json(
        server: &RpcServer,
        header: &Header,
        current_index: u32,
        next_hash: Option<UInt256>,
    ) -> Value {
        Value::Object(Self::header_fields_to_map(
            server,
            header,
            current_index,
            next_hash,
        ))
    }

    fn header_fields_to_map(
        server: &RpcServer,
        header: &Header,
        current_index: u32,
        next_hash: Option<UInt256>,
    ) -> Map<String, Value> {
        let hash = header.hash();
        let mut json = Map::with_capacity(14);
        json.insert("hash".to_string(), Value::String(hash.to_string()));
        json.insert("size".to_string(), json!(header.size()));
        json.insert("version".to_string(), json!(header.version()));
        json.insert(
            "previousblockhash".to_string(),
            Value::String(header.prev_hash().to_string()),
        );
        json.insert(
            "merkleroot".to_string(),
            Value::String(header.merkle_root().to_string()),
        );
        json.insert("time".to_string(), json!(header.timestamp()));
        json.insert(
            "nonce".to_string(),
            Value::String(format!("{:016X}", header.nonce())),
        );
        json.insert("index".to_string(), json!(header.index()));
        json.insert("primary".to_string(), json!(header.primary_index()));
        let system = server.system();
        let address_version = system.settings().address_version;
        let next_consensus = WalletHelper::to_address(header.next_consensus(), address_version);
        json.insert("nextconsensus".to_string(), Value::String(next_consensus));
        json.insert(
            "witnesses".to_string(),
            Value::Array(vec![header.witness.to_json()]),
        );
        let confirmations = current_index.saturating_sub(header.index()) + 1;
        json.insert("confirmations".to_string(), json!(confirmations));
        if let Some(hash) = next_hash {
            json.insert("nextblockhash".to_string(), Value::String(hash.to_string()));
        }
        json
    }

    fn parse_contract_identifier(
        params: &[Value],
        method: &str,
    ) -> Result<ContractNameOrHashOrId, RpcError> {
        parse_identifier(
            params,
            method,
            "contract identifier",
            "contract id",
            |value| {
                i32::try_from(value)
                    .ok()
                    .map(ContractNameOrHashOrId::from_id)
            },
            ContractNameOrHashOrId::try_parse,
        )
    }

    fn load_contract_state(
        store: &neo_storage::persistence::StoreCache,
        identifier: &ContractNameOrHashOrId,
    ) -> Result<Option<ContractState>, RpcError> {
        match identifier {
            ContractNameOrHashOrId::Id(id) => {
                ContractManagement::get_contract_by_id_from_store_cache(store, *id)
                    .map_err(internal_error)
            }
            ContractNameOrHashOrId::Hash(hash) => {
                ContractManagement::get_contract_from_store_cache(store, hash)
                    .map_err(internal_error)
            }
            ContractNameOrHashOrId::Name(name) => {
                let hash = Self::contract_name_to_hash(name)?;
                ContractManagement::get_contract_from_store_cache(store, &hash)
                    .map_err(internal_error)
            }
        }
    }

    fn contract_name_to_hash(name: &str) -> Result<UInt160, RpcError> {
        let registry = neo_execution::native::composition::standard_registry();
        if let Some(contract) = registry.get_by_name(name) {
            return Ok(contract.hash());
        }
        UInt160::from_str(name)
            .map_err(|err| invalid_params(format!("invalid contract identifier '{name}': {err}")))
    }

    fn resolve_contract_id(
        store: &neo_storage::persistence::StoreCache,
        identifier: &ContractNameOrHashOrId,
    ) -> Result<i32, RpcError> {
        if let ContractNameOrHashOrId::Id(id) = identifier {
            Ok(*id)
        } else {
            let contract = Self::load_contract_state(store, identifier)?
                .ok_or_else(RpcError::unknown_contract)?;
            Ok(contract.id)
        }
    }
}

struct DisplayJson<'a, T: std::fmt::Display>(&'a T);

impl<T: std::fmt::Display> Serialize for DisplayJson<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self.0)
    }
}

struct HexNonce(u64);

impl Serialize for HexNonce {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:016X}", self.0))
    }
}

#[derive(Serialize)]
struct RpcHeaderFields<'a> {
    hash: DisplayJson<'a, UInt256>,
    size: usize,
    version: u32,
    previousblockhash: DisplayJson<'a, UInt256>,
    merkleroot: DisplayJson<'a, UInt256>,
    time: u64,
    nonce: HexNonce,
    index: u32,
    primary: u8,
    nextconsensus: String,
    witnesses: [Value; 1],
    confirmations: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    nextblockhash: Option<DisplayJson<'a, UInt256>>,
}

impl<'a> RpcHeaderFields<'a> {
    fn new(
        header: &'a Header,
        hash: &'a UInt256,
        size: usize,
        next_consensus: String,
        current_index: u32,
        next_hash: Option<&'a UInt256>,
    ) -> Self {
        Self {
            hash: DisplayJson(hash),
            size,
            version: header.version(),
            previousblockhash: DisplayJson(header.prev_hash()),
            merkleroot: DisplayJson(header.merkle_root()),
            time: header.timestamp(),
            nonce: HexNonce(header.nonce()),
            index: header.index(),
            primary: header.primary_index(),
            nextconsensus: next_consensus,
            witnesses: [header.witness.to_json()],
            confirmations: current_index.saturating_sub(header.index()) + 1,
            nextblockhash: next_hash.map(DisplayJson),
        }
    }
}

#[derive(Serialize)]
struct RpcBlockFields<'a> {
    #[serde(flatten)]
    header: RpcHeaderFields<'a>,
    tx: Vec<Value>,
}

#[inline]
fn json_u32(value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    let _ = write!(&mut out, "{value}");
    out
}

#[inline]
fn json_display_string<T: std::fmt::Display>(value: &T) -> Vec<u8> {
    let mut out = Vec::with_capacity(70);
    let _ = write!(&mut out, "\"{value}\"");
    out
}

#[inline]
fn json_base64_string(b64: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(b64.len() + 2);
    out.push(b'"');
    out.extend_from_slice(b64.as_bytes());
    out.push(b'"');
    out
}

fn call_flags_to_string(flags: CallFlags) -> String {
    if flags.is_empty() {
        return "None".to_string();
    }
    if flags == CallFlags::READ_STATES {
        return "ReadStates".to_string();
    }
    if flags == CallFlags::WRITE_STATES {
        return "WriteStates".to_string();
    }
    if flags == CallFlags::ALLOW_CALL {
        return "AllowCall".to_string();
    }
    if flags == CallFlags::ALLOW_NOTIFY {
        return "AllowNotify".to_string();
    }
    if flags == CallFlags::STATES {
        return "States".to_string();
    }
    if flags == CallFlags::READ_ONLY {
        return "ReadOnly".to_string();
    }
    if flags == CallFlags::ALL {
        return "All".to_string();
    }

    let mut parts = Vec::new();
    if flags.contains(CallFlags::READ_STATES) {
        parts.push("ReadStates");
    }
    if flags.contains(CallFlags::WRITE_STATES) {
        parts.push("WriteStates");
    }
    if flags.contains(CallFlags::ALLOW_CALL) {
        parts.push("AllowCall");
    }
    if flags.contains(CallFlags::ALLOW_NOTIFY) {
        parts.push("AllowNotify");
    }
    parts.join(", ")
}

fn contract_state_to_json(contract: &ContractState) -> Value {
    let manifest_json_value = match contract.manifest.to_json() {
        Ok(value) => value,
        Err(err) => return json!({ "error": err.to_string() }),
    };
    let manifest_jtoken =
        match neo_primitives::codec::json::parse_strict_str(&manifest_json_value.to_string(), 128) {
            Ok(token) => token,
            Err(err) => return json!({ "error": err.to_string() }),
        };
    let tokens = Value::Array(
        contract
            .nef
            .tokens
            .iter()
            .map(|token| {
                let mut obj = Map::new();
                obj.insert("hash".to_string(), Value::String(token.hash.to_string()));
                obj.insert("method".to_string(), Value::String(token.method.clone()));
                obj.insert(
                    "paramcount".to_string(),
                    neo_primitives::codec::json::number_value(f64::from(token.parameters_count)),
                );
                obj.insert(
                    "hasreturnvalue".to_string(),
                    Value::Bool(token.has_return_value),
                );
                obj.insert(
                    "callflags".to_string(),
                    Value::String(call_flags_to_string(token.call_flags)),
                );
                Value::Object(obj)
            })
            .collect(),
    );
    let mut nef = Map::new();
    nef.insert(
        "magic".to_string(),
        neo_primitives::codec::json::number_value(f64::from(NefFile::MAGIC)),
    );
    nef.insert(
        "compiler".to_string(),
        Value::String(contract.nef.compiler.clone()),
    );
    nef.insert(
        "source".to_string(),
        Value::String(contract.nef.source.clone()),
    );
    nef.insert("tokens".to_string(), tokens);
    nef.insert(
        "script".to_string(),
        Value::String(Base64::encode(&contract.nef.script)),
    );
    nef.insert(
        "checksum".to_string(),
        neo_primitives::codec::json::number_value(f64::from(contract.nef.checksum)),
    );
    let mut obj = Map::new();
    obj.insert(
        "id".to_string(),
        neo_primitives::codec::json::number_value(f64::from(contract.id)),
    );
    obj.insert(
        "updatecounter".to_string(),
        neo_primitives::codec::json::number_value(f64::from(contract.update_counter)),
    );
    obj.insert("hash".to_string(), Value::String(contract.hash.to_string()));
    obj.insert("nef".to_string(), Value::Object(nef));
    obj.insert("manifest".to_string(), manifest_jtoken);
    Value::Object(obj)
}

#[cfg(test)]
mod tests;
