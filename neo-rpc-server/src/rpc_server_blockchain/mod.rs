//! Blockchain RPC endpoints (`RpcServer.Blockchain.cs`).

use crate::model::block_hash_or_index::BlockHashOrIndex as RpcBlockHashOrIndex;
use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    decode_read_base64, decode_read_bytes, internal_error, invalid_params, invalid_read_text,
    invalid_read_value, required_read_hash, required_read_param, required_read_u32,
    serialize_to_base64, trim_number_text,
};
use crate::rpc_server::{RpcHandler, RpcServer};
use crate::serialization::serializable_to_bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
use neo_cryptography::{Base64, ECCurve, ECPoint, Hex};
use neo_execution::contract_state::{ContractState, NefFile};
use neo_execution::native::{
    NeoToken,
    contract_management::{ContractManagement, PREFIX_CONTRACT},
    hash_index_state::HashIndexState,
    ledger_contract::{
        HashOrIndex, LedgerContract, PREFIX_BLOCK, PREFIX_BLOCK_HASH, PREFIX_CURRENT_BLOCK,
        PersistedTransactionState,
    },
};
use neo_primitives::CallFlags;
use neo_primitives::codec::json::as_csharp_boolean;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::{UINT160_SIZE, UINT256_SIZE, UInt160, UInt256};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::{Transaction, block::Block, header::Header};
use neo_storage::StorageKey;
use neo_storage::persistence::{ReadOnlyStore, SeekDirection, StoreCache};
use neo_vm::{BinarySerializer, StackValue};
use neo_wallets::helper::Helper as WalletHelper;
use num_traits::ToPrimitive;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::io::Write;
use std::sync::Arc;

struct BlockPosition {
    current_index: u32,
    next_hash: Option<UInt256>,
}

fn confirmations(current_index: u32, block_index: u32) -> u32 {
    // A row above the current tip has not been confirmed on this view.
    current_index
        .checked_sub(block_index)
        .map_or(0, |depth| depth.saturating_add(1))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ContractLookup {
    Id(i32),
    Hash(UInt160),
}

const MAX_CACHED_CONTRACT_BYTES: usize = 2 * 1024;
const MAX_VIEW_CACHED_CONTRACT_STATES: usize = 256;
const MAX_VIEW_CACHED_STORAGE_CONTRACT_IDS: usize = 512;

#[derive(Clone)]
pub(crate) struct CachedContractId {
    hash: UInt160,
    bytes: Arc<[u8]>,
    id: i32,
}

pub(crate) struct CachedStorageContractIds {
    view: (usize, u64),
    entries: std::collections::HashMap<UInt160, i32>,
}

pub(crate) struct CachedContractStates {
    view: (usize, u64),
    entries: std::collections::HashMap<ContractLookup, Arc<[u8]>>,
}

pub(crate) struct CachedCandidates {
    view: (usize, u64),
    gas: i64,
    raw: Arc<[u8]>,
    value: std::sync::OnceLock<Value>,
}

impl CachedCandidates {
    fn value(&self) -> Value {
        self.value
            .get_or_init(|| {
                serde_json::from_slice(&self.raw).expect("cached getcandidates JSON must parse")
            })
            .clone()
    }
}

pub(crate) struct CachedNativeContracts {
    view: (usize, u64),
    raw: Arc<[u8]>,
    value: std::sync::OnceLock<Value>,
}

impl CachedNativeContracts {
    fn value(&self) -> Value {
        self.value
            .get_or_init(|| {
                serde_json::from_slice(&self.raw)
                    .expect("cached getnativecontracts JSON must parse")
            })
            .clone()
    }
}

pub(crate) struct CachedNextBlockValidators {
    view: (usize, u64),
    raw: Arc<[u8]>,
    value: std::sync::OnceLock<Value>,
}

impl CachedNextBlockValidators {
    fn value(&self) -> Value {
        self.value
            .get_or_init(|| {
                serde_json::from_slice(&self.raw)
                    .expect("cached getnextblockvalidators JSON must parse")
            })
            .clone()
    }
}

pub(crate) struct CachedCommitteeJson {
    view: (usize, u64),
    raw: Arc<[u8]>,
    value: std::sync::OnceLock<Value>,
}

impl CachedCommitteeJson {
    fn value(&self) -> Value {
        self.value
            .get_or_init(|| {
                serde_json::from_slice(&self.raw).expect("cached getcommittee JSON must parse")
            })
            .clone()
    }
}

#[inline]
fn write_base64_json_string(bytes: &[u8], out: &mut Vec<u8>) {
    let encoded_len = base64::encoded_len(bytes.len(), true).unwrap_or(0);
    out.reserve(encoded_len + 2);
    out.push(b'"');
    if encoded_len > 0 {
        let start = out.len();
        out.resize(start + encoded_len, 0);
        let written = STANDARD
            .encode_slice(bytes, &mut out[start..])
            .expect("base64::encoded_len reserves exact output size");
        out.truncate(start + written);
    }
    out.push(b'"');
}

#[derive(Clone)]
struct CachedCommittee {
    bytes: Arc<[u8]>,
    members: Arc<[ECPoint]>,
}

struct MemPoolSnapshot {
    verified: Vec<UInt256>,
    verbose: Option<(u32, Vec<UInt256>)>,
}

impl MemPoolSnapshot {
    fn into_value(self) -> Value {
        let as_array = |hashes: Vec<UInt256>| {
            Value::Array(
                hashes
                    .into_iter()
                    .map(|hash| Value::String(hash.to_hex_string()))
                    .collect(),
            )
        };
        let Some((height, unverified)) = self.verbose else {
            return as_array(self.verified);
        };
        let mut result = Map::with_capacity(3);
        result.insert("height".to_string(), json!(height));
        result.insert("verified".to_string(), as_array(self.verified));
        result.insert("unverified".to_string(), as_array(unverified));
        Value::Object(result)
    }

    fn into_raw(self) -> Result<Vec<u8>, RpcError> {
        fn write_list(out: &mut Vec<u8>, hashes: &[UInt256]) {
            out.push(b'[');
            write_json_hashes(out, hashes);
            out.push(b']');
        }

        // 66 ASCII bytes per hash plus quotes and a separator.
        let count =
            self.verified.len() + self.verbose.as_ref().map_or(0, |(_, hashes)| hashes.len());
        let mut out = Vec::with_capacity(count * 69 + 64);
        if let Some((height, unverified)) = self.verbose {
            write!(out, "{{\"height\":{height},\"verified\":").map_err(internal_error)?;
            write_list(&mut out, &self.verified);
            out.extend_from_slice(b",\"unverified\":");
            write_list(&mut out, &unverified);
            out.push(b'}');
        } else {
            write_list(&mut out, &self.verified);
        }
        Ok(out)
    }
}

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
            "experimental_gettransactionstatus" => crate::exchange_api::get_transaction_status,
            "experimental_getfeeinfo" => crate::exchange_api::get_fee_info,
            "experimental_validaterawtransaction" => Self::validate_raw_transaction,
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
                "getrawmempool" => Some(Arc::new(Self::get_raw_mem_pool_raw)),
                "getrawtransaction" => Some(Arc::new(Self::get_raw_transaction_raw)),
                "getcontractstate" => Some(Arc::new(Self::get_contract_state_raw)),
                "getstorage" => Some(Arc::new(Self::get_storage_raw)),
                "findstorage" => Some(Arc::new(Self::find_storage_raw)),
                "getnativecontracts" => Some(Arc::new(Self::get_native_contracts_raw)),
                "getnextblockvalidators" => Some(Arc::new(Self::get_next_block_validators_raw)),
                "getcandidates" => Some(Arc::new(Self::get_candidates_raw)),
                "gettransactionheight" => Some(Arc::new(Self::get_transaction_height_raw)),
                "getcommittee" => Some(Arc::new(Self::get_committee_raw)),
                _ => None,
            };
            // getrawmempool may wait for the pool and format thousands of hashes.
            // getblockhash can wait for a snapshot reader slot even for a tiny request.
            let inline_safe = matches!(
                name,
                "getbestblockhash" | "getblockcount" | "getblockheadercount"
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

    fn validate_raw_transaction(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        // Embedders may register this entire list without the node's experimental
        // filter. Keep the opt-in here so REST can still call the shared check.
        if !server.settings().enable_experimental_methods {
            return Err(RpcError::method_not_found());
        }
        crate::exchange_api::validate_raw_transaction(server, params)
    }

    /// Live MDBX point reads can panic if no MVCC reader slot is available.
    /// Acquire one fallibly before invoking ledger methods. In-memory point
    /// reads keep using the existing direct cache without a snapshot.
    fn point_read_store(system: &neo_system::NeoSystem) -> Result<StoreCache, RpcError> {
        if system.store().is_memory_mapped() {
            system.try_read_snapshot().map_err(internal_error)
        } else {
            Ok(system.store_cache())
        }
    }

    /// Read one ledger record. Only an in-memory store can skip fallible view
    /// acquisition. Decode the borrowed bytes before releasing the view.
    fn read_ledger_item<T, E: ToString>(
        system: &neo_system::NeoSystem,
        key: StorageKey,
        decode: impl FnOnce(&[u8]) -> Result<T, E>,
    ) -> Result<Option<T>, RpcError> {
        let store = system.store();
        let item = if store.is_in_memory() && !store.is_memory_mapped() {
            key.with_serialized_bytes(|bytes| store.with_raw_value(bytes, decode))
        } else {
            let snapshot = store.try_snapshot().map_err(internal_error)?;
            key.with_serialized_bytes(|bytes| snapshot.with_raw_value(bytes, decode))
        };
        item.transpose().map_err(internal_error)
    }

    fn current_block_state(system: &neo_system::NeoSystem) -> Result<HashIndexState, RpcError> {
        let key = StorageKey::create(LedgerContract::ID, PREFIX_CURRENT_BLOCK);
        Self::read_ledger_item(system, key, LedgerContract::decode_current_block_state)?
            .ok_or_else(|| internal_error("Ledger current-block pointer is missing"))
    }

    fn best_block_hash_val(server: &RpcServer) -> Result<UInt256, RpcError> {
        Ok(Self::current_block_state(&server.system())?.hash)
    }

    fn get_best_block_hash(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Ok(Value::String(
            Self::best_block_hash_val(server)?.to_hex_string(),
        ))
    }

    fn get_best_block_hash_raw(server: &RpcServer, _params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(json_hash(Self::best_block_hash_val(server)?))
    }

    pub(crate) fn block_count_val(system: &neo_system::NeoSystem) -> Result<u32, RpcError> {
        Ok(Self::current_block_state(system)?.index.saturating_add(1))
    }

    fn get_block_count(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Ok(json!(Self::block_count_val(&server.system())?))
    }

    fn get_block_count_raw(server: &RpcServer, _params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(json_u32(Self::block_count_val(&server.system())?))
    }

    fn block_header_count_val(server: &RpcServer) -> Result<u32, RpcError> {
        let system = server.system();
        // As in C# HeaderCache.Last, a cached tip takes precedence even when it trails storage.
        if let Some(index) = system.context().header_cache().last_index() {
            return Ok(index.saturating_add(1));
        }
        Self::block_count_val(&system)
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
        let height = required_read_u32(params, 0, "height")?;
        let key = StorageKey::create_with_uint32(LedgerContract::ID, PREFIX_BLOCK_HASH, height);
        Self::read_ledger_item(&server.system(), key, UInt256::from_bytes)?
            .ok_or_else(RpcError::unknown_height)
    }

    fn get_block_hash(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Ok(Value::String(
            Self::block_hash_val(server, params)?.to_hex_string(),
        ))
    }

    fn get_block_hash_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(json_hash(Self::block_hash_val(server, params)?))
    }

    fn read_block(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<(Block, Option<BlockPosition>), RpcError> {
        let identifier = Self::parse_block_identifier(params)?;
        let verbose = params.get(1).is_some_and(as_csharp_boolean);
        // Even the binary form may need one row per transaction.
        let store = server
            .system()
            .try_read_snapshot()
            .map_err(internal_error)?;
        let ledger = LedgerContract::new();
        let block = Self::fetch_payload_block(&ledger, &store, &identifier)?;
        let position = Self::block_position(&ledger, &store, block.header.index(), verbose)?;
        Ok((block, position))
    }

    fn get_block(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let _span = tracing::info_span!("rpc_get_block").entered();
        let (block, position) = Self::read_block(server, params)?;
        match position {
            Some(pos) => Ok(Self::block_to_json(
                server,
                &block,
                pos.current_index,
                pos.next_hash,
            )),
            None => Ok(Value::String(serialize_to_base64(&block)?)),
        }
    }

    fn get_block_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let _span = tracing::info_span!("rpc_get_block").entered();
        let (block, position) = Self::read_block(server, params)?;
        let Some(BlockPosition {
            current_index,
            next_hash,
        }) = position
        else {
            return json_base64_string(serializable_to_bytes(&block).map_err(internal_error)?);
        };
        let system = server.system();
        let settings = system.settings();
        let hash = block.header.hash();
        let next_consensus =
            WalletHelper::to_address(block.header.next_consensus(), settings.address_version);
        let payload = RpcBlockFields {
            header: RpcHeaderFields::new(
                &block.header,
                &hash,
                block.size(),
                next_consensus,
                current_index,
                next_hash.as_ref(),
            ),
            tx: RpcTransactions {
                transactions: &block.transactions,
                settings,
            },
        };
        serde_json::to_vec(&payload).map_err(internal_error)
    }

    fn read_header(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<(Header, Option<BlockPosition>), RpcError> {
        let identifier = Self::parse_block_identifier(params)?;
        let verbose = params.get(1).is_some_and(as_csharp_boolean);
        let system = server.system();
        let store = if verbose || matches!(identifier, RpcBlockHashOrIndex::Index(_)) {
            system.try_read_snapshot().map_err(internal_error)?
        } else {
            // A binary header by hash only needs its trimmed block.
            Self::point_read_store(&system)?
        };
        let ledger = LedgerContract::new();
        let header = Self::fetch_header(&ledger, &store, &identifier)?;
        let position = Self::block_position(&ledger, &store, header.index(), verbose)?;
        Ok((header, position))
    }

    fn get_block_header(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let (header, position) = Self::read_header(server, params)?;
        match position {
            Some(pos) => Ok(Self::header_to_json(
                server,
                &header,
                pos.current_index,
                pos.next_hash,
            )),
            None => Ok(Value::String(serialize_to_base64(&header)?)),
        }
    }

    fn get_block_header_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let (header, position) = Self::read_header(server, params)?;
        let Some(BlockPosition {
            current_index,
            next_hash,
        }) = position
        else {
            return json_base64_string(serializable_to_bytes(&header).map_err(internal_error)?);
        };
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
        Ok(Self::mem_pool_snapshot(server, params)?.into_value())
    }

    fn get_raw_mem_pool_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Self::mem_pool_snapshot(server, params)?.into_raw()
    }

    fn mem_pool_snapshot(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<MemPoolSnapshot, RpcError> {
        let include_unverified = params.first().is_some_and(as_csharp_boolean);

        let system = server.system();
        // As in GetRawMemPool, read the height before copying any pool data.
        let height = include_unverified
            .then(|| Self::current_block_state(&system).map(|state| state.index))
            .transpose()?;
        let pool = system.context().memory_pool_handle();
        let guard = pool.lock();
        Ok(MemPoolSnapshot {
            verified: guard.verified_hashes(),
            verbose: height.map(|tip| (tip, guard.unverified_hashes())),
        })
    }

    fn get_raw_transaction_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let _span = tracing::info_span!("rpc_get_raw_transaction").entered();
        let hash = required_read_hash(params, 0, "hash")?;
        let verbose = params.get(1).is_some_and(as_csharp_boolean);
        let system = server.system();

        if !verbose {
            let pool_arc = system.context().memory_pool_handle();
            if let Some(tx) = pool_arc.lock().try_get(&hash) {
                return json_base64_string(tx.try_to_bytes().map_err(internal_error)?);
            }
            let store = Self::point_read_store(&system)?;
            let ledger = LedgerContract::new();
            let state = ledger
                .get_transaction_state(&store, &hash)
                .map_err(internal_error)?
                .ok_or_else(RpcError::unknown_transaction)?;
            let tx = state.into_transaction();
            drop(store);
            return json_base64_string(tx.try_to_bytes().map_err(internal_error)?);
        }

        let store = system.try_read_snapshot().map_err(internal_error)?;
        let ledger = LedgerContract::new();
        let state = ledger
            .get_transaction_state(&store, &hash)
            .map_err(internal_error)?;
        let tx_from_pool = if state.is_none() {
            let pool_arc = system.context().memory_pool_handle();
            pool_arc.lock().try_get(&hash)
        } else {
            None
        };
        let tx = tx_from_pool
            .as_deref()
            .or_else(|| state.as_ref().map(PersistedTransactionState::transaction))
            .ok_or_else(RpcError::unknown_transaction)?;
        let metadata = if let Some(state) = state.as_ref() {
            let block_index = state.block_index();
            let current_index = ledger.current_index(&store).map_err(internal_error)?;
            let lookup_hash = ledger
                .get_block_hash_by_index(&store, block_index)
                .map_err(internal_error)?
                .ok_or_else(|| internal_error("missing block index for persisted transaction"))?;
            let header = Self::stored_header(&store, &lookup_hash)?
                .ok_or_else(|| internal_error("missing block header for persisted transaction"))?;
            Some((
                confirmations(current_index, header.index()),
                header.try_hash().map_err(internal_error)?,
                header.timestamp(),
            ))
        } else {
            None
        };
        drop(store);
        let payload = RpcTxVerbose {
            tx: RpcTx::new(tx, system.settings()),
            confirmations: metadata.as_ref().map(|(c, _, _)| *c),
            blockhash: metadata.as_ref().map(|(_, h, _)| DisplayJson(h)),
            blocktime: metadata.as_ref().map(|(_, _, t)| *t),
        };
        serde_json::to_vec(&payload).map_err(internal_error)
    }

    fn get_raw_transaction(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        Self::transaction_response(
            server,
            params,
            |bytes| Ok(Value::String(Base64::encode(bytes))),
            Ok,
        )
    }

    fn transaction_response<T>(
        server: &RpcServer,
        params: &[Value],
        binary: impl FnOnce(Vec<u8>) -> Result<T, RpcError>,
        verbose_json: impl FnOnce(Value) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let _span = tracing::info_span!("rpc_get_raw_transaction").entered();
        let hash = required_read_hash(params, 0, "hash")?;
        let verbose = params.get(1).is_some_and(as_csharp_boolean);
        let system = server.system();

        // For non-verbose reads, check the mempool first to avoid opening a
        // storage snapshot for unconfirmed transactions. For verbose reads,
        // confirmed transactions must inspect LedgerContract anyway, so check
        // storage first and avoid locking the global mempool mutex on hits.
        if !verbose {
            let pool_arc = system.context().memory_pool_handle();
            if let Some(tx) = pool_arc.lock().try_get(&hash) {
                return binary(tx.try_to_bytes().map_err(internal_error)?);
            }
            let store = Self::point_read_store(&system)?;
            let ledger = LedgerContract::new();
            let state = ledger
                .get_transaction_state(&store, &hash)
                .map_err(internal_error)?
                .ok_or_else(RpcError::unknown_transaction)?;
            let tx = state.into_transaction();
            drop(store);
            return binary(tx.try_to_bytes().map_err(internal_error)?);
        }

        let store = system.try_read_snapshot().map_err(internal_error)?;
        let ledger = LedgerContract::new();
        let state = ledger
            .get_transaction_state(&store, &hash)
            .map_err(internal_error)?;

        let tx_from_pool = if state.is_none() {
            let pool_arc = system.context().memory_pool_handle();
            pool_arc.lock().try_get(&hash)
        } else {
            None
        };

        let tx = tx_from_pool
            .as_deref()
            .or_else(|| state.as_ref().map(PersistedTransactionState::transaction))
            .ok_or_else(RpcError::unknown_transaction)?;

        let metadata = if let Some(state) = state.as_ref() {
            let block_index = state.block_index();
            let current_index = ledger.current_index(&store).map_err(internal_error)?;
            let lookup_hash = ledger
                .get_block_hash_by_index(&store, block_index)
                .map_err(internal_error)?
                .ok_or_else(|| internal_error("missing block index for persisted transaction"))?;
            let header = Self::stored_header(&store, &lookup_hash)?
                .ok_or_else(|| internal_error("missing block header for persisted transaction"))?;
            Some((
                confirmations(current_index, header.index()),
                header.try_hash().map_err(internal_error)?,
                header.timestamp(),
            ))
        } else {
            None
        };
        // Formatting and serialization must not hold a database reader slot.
        drop(store);
        let mut json = tx.to_json(system.settings());
        if let (Value::Object(obj), Some((confirmations, block_hash, block_time))) =
            (&mut json, metadata)
        {
            obj.insert("confirmations".to_string(), json!(confirmations));
            obj.insert(
                "blockhash".to_string(),
                Value::String(block_hash.to_string()),
            );
            obj.insert("blocktime".to_string(), json!(block_time));
        }

        verbose_json(json)
    }

    fn get_contract_state(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let raw = Self::get_contract_state_raw_arc(server, params)?;
        serde_json::from_slice(&raw).map_err(internal_error)
    }

    fn get_contract_state_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(Self::get_contract_state_raw_arc(server, params)?.to_vec())
    }

    fn get_contract_state_raw_arc(
        server: &RpcServer,
        params: &[Value],
    ) -> Result<Arc<[u8]>, RpcError> {
        use neo_storage::persistence::data_cache::DataCacheConfig;

        let identifier = Self::contract_parameter(params)?;
        let lookup = Self::contract_lookup(identifier)?;
        let system = server.system();
        let snapshot = system.store().try_snapshot().map_err(internal_error)?;
        let view = snapshot.pinned_rpc_view();
        if let Some(view) = view
            && let Some(hit) = server.contract_states.try_read().and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|cached| cached.view == view)
                    .and_then(|cached| cached.entries.get(&lookup).cloned())
            })
        {
            drop(snapshot);
            return Ok(hit);
        }
        let store = StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                track_reads_in_write_cache: false,
                ..DataCacheConfig::default()
            },
        );
        let contract =
            Self::load_contract_state(&store, lookup)?.ok_or_else(RpcError::unknown_contract)?;
        drop(store);
        let value = contract_state_to_json(&contract);
        let raw: Arc<[u8]> = serde_json::to_vec(&value).map_err(internal_error)?.into();
        if let Some(view) = view
            && let Some(mut guard) = server.contract_states.try_write()
        {
            let cache = if guard.as_ref().is_some_and(|existing| existing.view == view) {
                guard.as_mut().expect("verified Some")
            } else {
                guard.insert(CachedContractStates {
                    view,
                    entries: std::collections::HashMap::new(),
                })
            };
            if cache.entries.len() < MAX_VIEW_CACHED_CONTRACT_STATES
                || cache.entries.contains_key(&lookup)
            {
                cache.entries.insert(lookup, Arc::clone(&raw));
            }
        }
        Ok(raw)
    }

    // String parameters use JToken.AsString. Arrays and objects always contain
    // punctuation that cannot form a valid Base64 string.
    fn storage_key_bytes(value: &Value) -> Option<Vec<u8>> {
        match value {
            Value::String(s) => decode_read_base64(s),
            Value::Bool(b) => decode_read_base64(if *b { "true" } else { "false" }),
            Value::Number(_) => decode_read_base64(
                &neo_primitives::codec::json::to_csharp_json_string(value, false).ok()?,
            ),
            _ => None,
        }
    }

    fn storage_lookup(
        server: &RpcServer,
        identifier: &Value,
        key: Result<Vec<u8>, RpcError>,
        range: bool,
    ) -> Result<(StoreCache, StorageKey), RpcError> {
        let system = server.system();
        match Self::contract_lookup(identifier)? {
            ContractLookup::Id(id) => {
                let key = StorageKey::new(id, key?);
                let store = if range {
                    system.try_read_snapshot().map_err(internal_error)?
                } else {
                    Self::point_read_store(&system)?
                };
                Ok((store, key))
            }
            lookup => {
                // Keep decoding outside the snapshot, but report an unknown contract
                // before an invalid string key, as RpcServer.Blockchain does.
                use neo_storage::persistence::data_cache::DataCacheConfig;
                let snapshot = system.store().try_snapshot().map_err(internal_error)?;
                let view = snapshot.pinned_rpc_view();
                let store = StoreCache::new_from_snapshot_with_config(
                    snapshot,
                    DataCacheConfig {
                        enable_hot_key_cache: false,
                        track_reads_in_write_cache: false,
                        ..DataCacheConfig::default()
                    },
                );
                let id = Self::resolve_contract_id_in_view(server, &store, view, lookup)?;
                Ok((store, StorageKey::new(id, key?)))
            }
        }
    }

    fn resolve_contract_id_from_snapshot(
        server: &RpcServer,
        snapshot: &dyn neo_storage::persistence::StoreSnapshot,
        view: Option<(usize, u64)>,
        lookup: ContractLookup,
    ) -> Result<i32, RpcError> {
        let hash = match lookup {
            ContractLookup::Id(id) => return Ok(id),
            ContractLookup::Hash(hash) => hash,
        };
        if let Some(view) = view
            && let Some(id) = server.storage_contract_ids.try_read().and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|cached| cached.view == view)
                    .and_then(|cached| cached.entries.get(&hash).copied())
            })
        {
            return Ok(id);
        }
        let mut raw_key = [0u8; 4 + 1 + UINT160_SIZE];
        raw_key[..4].copy_from_slice(&ContractManagement::ID.to_le_bytes());
        raw_key[4] = PREFIX_CONTRACT;
        raw_key[5..].copy_from_slice(hash.as_byte_slice());
        let mut decoded: Option<Result<i32, RpcError>> = None;
        let found = snapshot.with_raw_value_bytes(&raw_key, &mut |bytes| {
            if bytes.is_empty() {
                return;
            }
            if view.is_none()
                && bytes.len() <= MAX_CACHED_CONTRACT_BYTES
                && let Some(cached) = server
                    .storage_contract_id
                    .try_read()
                    .and_then(|slot| slot.as_ref().filter(|entry| entry.hash == hash).cloned())
                && cached.bytes.as_ref() == bytes
            {
                decoded = Some(Ok(cached.id));
                return;
            }
            decoded = Some(
                ContractManagement::deserialize_contract_state(bytes)
                    .map(|state| state.id)
                    .map_err(internal_error),
            );
        });
        if !found {
            return Err(RpcError::unknown_contract());
        }
        let id = decoded.ok_or_else(RpcError::unknown_contract)??;
        if let Some(view) = view
            && let Some(mut guard) = server.storage_contract_ids.try_write()
        {
            let cache = if guard.as_ref().is_some_and(|existing| existing.view == view) {
                guard.as_mut().expect("verified Some")
            } else {
                guard.insert(CachedStorageContractIds {
                    view,
                    entries: std::collections::HashMap::new(),
                })
            };
            if cache.entries.len() < MAX_VIEW_CACHED_STORAGE_CONTRACT_IDS
                || cache.entries.contains_key(&hash)
            {
                cache.entries.insert(hash, id);
            }
        }
        Ok(id)
    }

    fn get_storage(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let identifier = Self::contract_parameter(params)?;
        let key = required_read_param(params, 1, "base64Key")?;
        let bytes =
            Self::storage_key_bytes(key).ok_or_else(|| invalid_params("Invalid storage key"));
        let (store, storage_key) = Self::storage_lookup(server, identifier, bytes, false)?;
        let value = store
            .get(&storage_key)
            .ok_or_else(RpcError::unknown_storage_item)?;
        drop(store);
        Ok(Value::String(Base64::encode(&*value.value_bytes())))
    }

    fn get_storage_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let identifier = Self::contract_parameter(params)?;
        let key = required_read_param(params, 1, "base64Key")?;
        let bytes =
            Self::storage_key_bytes(key).ok_or_else(|| invalid_params("Invalid storage key"));
        let lookup = Self::contract_lookup(identifier)?;
        if matches!(lookup, ContractLookup::Id(_))
            && let Err(err) = bytes
        {
            return Err(err);
        }
        let system = server.system();
        let snapshot = system.store().try_snapshot().map_err(internal_error)?;
        let view = snapshot.pinned_rpc_view();
        // Preserve C# error precedence: unknown contract before invalid key.
        let contract_id =
            Self::resolve_contract_id_from_snapshot(server, snapshot.as_ref(), view, lookup)?;
        let key_bytes = bytes?;
        let mut stack_key = [0u8; 4 + 64];
        let heap_key;
        let raw_key: &[u8] = if key_bytes.len() <= 64 {
            stack_key[..4].copy_from_slice(&contract_id.to_le_bytes());
            stack_key[4..4 + key_bytes.len()].copy_from_slice(&key_bytes);
            &stack_key[..4 + key_bytes.len()]
        } else {
            let mut v = Vec::with_capacity(4 + key_bytes.len());
            v.extend_from_slice(&contract_id.to_le_bytes());
            v.extend_from_slice(&key_bytes);
            heap_key = v;
            &heap_key
        };
        let mut out = Vec::new();
        let found = snapshot.with_raw_value_bytes(raw_key, &mut |val| {
            write_base64_json_string(val, &mut out);
        });
        drop(snapshot);
        if !found {
            return Err(RpcError::unknown_storage_item());
        }
        Ok(out)
    }

    fn find_storage(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
        let identifier = Self::contract_parameter(params)?;
        let prefix = required_read_param(params, 1, "base64KeyPrefix")?;
        let start = match params.get(2) {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => decode_read_bytes(value)?,
        };
        let prefix_bytes = match Self::storage_key_bytes(prefix) {
            Some(bytes) if start.is_empty() || start.starts_with(&bytes) => Ok(bytes),
            Some(_) => Err(invalid_params(
                "Invalid 'start': must start with the given prefix",
            )),
            None => Err(match prefix {
                Value::String(text) => invalid_read_text("Invalid Base64 string", text),
                _ => invalid_read_value("Invalid Base64 string", prefix),
            }),
        };
        let (snapshot_cache, prefix_key) =
            Self::storage_lookup(server, identifier, prefix_bytes, true)?;
        let start_key = (!start.is_empty()).then(|| StorageKey::new(prefix_key.id(), start));
        let page_size = server.settings().find_storage_page_size;
        let mut entries = snapshot_cache.seek_limited(
            Some(&prefix_key),
            start_key.as_ref(),
            SeekDirection::Forward,
            page_size.saturating_add(1),
        );
        drop(snapshot_cache);
        let truncated = entries.len() > page_size;
        if truncated {
            entries.truncate(page_size);
        }

        // Use the last returned key, never the lookahead row. Empty pages keep the cursor.
        let next = entries
            .last()
            .map(|(key, _)| key)
            .or(start_key.as_ref())
            .map_or_default(|key| Base64::encode(key.suffix()));
        let mut results = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let key = Base64::encode(key.suffix());
            let value = Base64::encode(value.value_bytes());
            results.push(Value::Object(Map::from_iter([
                ("key".into(), Value::String(key)),
                ("value".into(), Value::String(value)),
            ])));
        }

        Ok(Value::Object(Map::from_iter([
            ("truncated".into(), Value::Bool(truncated)),
            ("next".into(), Value::String(next)),
            ("results".into(), Value::Array(results)),
        ])))
    }

    fn find_storage_raw(server: &RpcServer, params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let identifier = Self::contract_parameter(params)?;
        let prefix = required_read_param(params, 1, "base64KeyPrefix")?;
        let start = match params.get(2) {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => decode_read_bytes(value)?,
        };
        let prefix_bytes = match Self::storage_key_bytes(prefix) {
            Some(bytes) if start.is_empty() || start.starts_with(&bytes) => Ok(bytes),
            Some(_) => Err(invalid_params(
                "Invalid 'start': must start with the given prefix",
            )),
            None => Err(match prefix {
                Value::String(text) => invalid_read_text("Invalid Base64 string", text),
                _ => invalid_read_value("Invalid Base64 string", prefix),
            }),
        };
        let lookup = Self::contract_lookup(identifier)?;
        if matches!(lookup, ContractLookup::Id(_))
            && let Err(err) = prefix_bytes
        {
            return Err(err);
        }
        let system = server.system();
        let snapshot = system.store().try_snapshot().map_err(internal_error)?;
        let view = snapshot.pinned_rpc_view();
        let contract_id =
            Self::resolve_contract_id_from_snapshot(server, snapshot.as_ref(), view, lookup)?;
        let prefix_bytes = prefix_bytes?;
        let mut raw_prefix = Vec::with_capacity(4 + prefix_bytes.len());
        raw_prefix.extend_from_slice(&contract_id.to_le_bytes());
        raw_prefix.extend_from_slice(&prefix_bytes);
        let raw_start = (!start.is_empty()).then(|| {
            let mut v = Vec::with_capacity(4 + start.len());
            v.extend_from_slice(&contract_id.to_le_bytes());
            v.extend_from_slice(&start);
            v
        });
        let page_size = server.settings().find_storage_page_size;
        let mut entries = snapshot.seek_limited_bytes(
            Some(&raw_prefix),
            raw_start.as_deref(),
            SeekDirection::Forward,
            page_size.saturating_add(1),
        );
        drop(snapshot);
        let truncated = entries.len() > page_size;
        if truncated {
            entries.truncate(page_size);
        }

        let next_bytes: &[u8] = entries
            .last()
            .map(|(key, _)| key.get(4..).unwrap_or_default())
            .or_else(|| raw_start.as_deref().map(|s| s.get(4..).unwrap_or_default()))
            .unwrap_or_default();
        let mut out = Vec::with_capacity(64 + entries.len() * 96);
        out.extend_from_slice(if truncated {
            b"{\"truncated\":true,\"next\":"
        } else {
            b"{\"truncated\":false,\"next\":"
        });
        write_base64_json_string(next_bytes, &mut out);
        out.extend_from_slice(b",\"results\":[");
        for (idx, (key, value)) in entries.iter().enumerate() {
            if idx > 0 {
                out.push(b',');
            }
            out.extend_from_slice(b"{\"key\":");
            write_base64_json_string(key.get(4..).unwrap_or_default(), &mut out);
            out.extend_from_slice(b",\"value\":");
            write_base64_json_string(value, &mut out);
            out.push(b'}');
        }
        out.extend_from_slice(b"]}");
        Ok(out)
    }

    fn execute_get_native_contracts(
        server: &RpcServer,
        need_value: bool,
    ) -> Result<(Vec<u8>, Option<Value>), RpcError> {
        use neo_storage::persistence::data_cache::DataCacheConfig;

        let snapshot = server
            .system()
            .store()
            .try_snapshot()
            .map_err(internal_error)?;
        let view = snapshot.pinned_rpc_view();
        if let Some(view) = view {
            let hit = server
                .native_contracts
                .read()
                .as_ref()
                .filter(|entry| entry.view == view)
                .cloned();
            if let Some(hit) = hit {
                drop(snapshot);
                return if need_value {
                    Ok((Vec::new(), Some(hit.value())))
                } else {
                    Ok((hit.raw.to_vec(), None))
                };
            }
        }

        let registry = neo_execution::native::composition::standard_registry();
        let store = StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                ..DataCacheConfig::default()
            },
        );
        let mut contract_states = Vec::with_capacity(registry.contracts().size_hint().0);
        for contract in registry.contracts() {
            if let Some(state) =
                ContractManagement::get_contract_from_store_cache(&store, &contract.hash())
                    .map_err(internal_error)?
            {
                contract_states.push(state);
            }
        }
        drop(store);
        contract_states.sort_by_key(|state| std::cmp::Reverse(state.id));

        let value = Value::Array(contract_states.iter().map(contract_state_to_json).collect());
        if let Some(view) = view {
            let raw = serde_json::to_vec(&value).map_err(internal_error)?;
            let raw_arc: Arc<[u8]> = Arc::from(raw.as_slice());
            let value_cell = std::sync::OnceLock::new();
            let result = if need_value {
                let _ = value_cell.set(value.clone());
                (Vec::new(), Some(value))
            } else {
                let _ = value_cell.set(value);
                (raw, None)
            };
            let entry = Arc::new(CachedNativeContracts {
                view,
                raw: raw_arc,
                value: value_cell,
            });
            let previous = server.native_contracts.write().replace(entry);
            drop(previous);
            return Ok(result);
        }

        if need_value {
            Ok((Vec::new(), Some(value)))
        } else {
            Ok((serde_json::to_vec(&value).map_err(internal_error)?, None))
        }
    }

    fn get_native_contracts(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let (_, value) = Self::execute_get_native_contracts(server, true)?;
        Ok(value.expect("need_value=true always returns Some(Value)"))
    }

    fn get_native_contracts_raw(
        server: &RpcServer,
        _params: &[Value],
    ) -> Result<Vec<u8>, RpcError> {
        let (raw, _) = Self::execute_get_native_contracts(server, false)?;
        Ok(raw)
    }

    fn execute_get_next_block_validators(
        server: &RpcServer,
        need_value: bool,
    ) -> Result<(Vec<u8>, Option<Value>), RpcError> {
        use neo_storage::persistence::data_cache::DataCacheConfig;

        let system = server.system();
        let settings = system.settings();
        let snapshot = system.store().try_snapshot().map_err(internal_error)?;
        let view = snapshot.pinned_rpc_view();
        if let Some(view) = view {
            let hit = server
                .next_block_validators
                .read()
                .as_ref()
                .filter(|entry| entry.view == view)
                .cloned();
            if let Some(hit) = hit {
                drop(snapshot);
                return if need_value {
                    Ok((Vec::new(), Some(hit.value())))
                } else {
                    Ok((hit.raw.to_vec(), None))
                };
            }
        }

        let store = StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                ..DataCacheConfig::default()
            },
        );
        let snapshot_cache = store.data_cache();
        let neo = NeoToken::new();
        let committee = Self::stored_committee(&store)
            .ok_or_else(|| internal_error("committee not available"))?;
        let mut validators: Vec<_> = committee
            .iter()
            .take(settings.validators_count as usize)
            .collect();
        validators.sort_unstable();
        let mut rows = Vec::with_capacity(validators.len());
        for point in validators {
            let votes = neo
                .get_candidate_vote_snapshot(snapshot_cache, point)
                .map_err(internal_error)?;
            let votes_i32 = votes
                .to_i32()
                .ok_or_else(|| internal_error("Validator vote count exceeds i32 range"))?;
            rows.push((point, votes_i32));
        }
        drop(store);

        const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
        let mut raw = Vec::with_capacity(rows.len() * 100 + 2);
        raw.push(b'[');
        let mut val_items = need_value.then(|| Vec::with_capacity(rows.len()));
        for (idx, (point, votes)) in rows.into_iter().enumerate() {
            if idx > 0 {
                raw.push(b',');
            }
            let pk_bytes = point.as_bytes();
            let mut hex_buf = [0u8; 66];
            for (i, &b) in pk_bytes.iter().enumerate() {
                hex_buf[i * 2] = HEX_LOWER[(b >> 4) as usize];
                hex_buf[i * 2 + 1] = HEX_LOWER[(b & 0x0f) as usize];
            }
            raw.extend_from_slice(b"{\"publickey\":\"");
            raw.extend_from_slice(&hex_buf[..pk_bytes.len() * 2]);
            write!(raw, "\",\"votes\":{votes}}}").map_err(internal_error)?;
            if let Some(items) = val_items.as_mut() {
                items.push(json!({
                    "publickey": std::str::from_utf8(&hex_buf[..pk_bytes.len() * 2]).unwrap_or_default(),
                    "votes": votes,
                }));
            }
        }
        raw.push(b']');

        if let Some(view) = view {
            let raw_arc: Arc<[u8]> = Arc::from(raw.as_slice());
            let value_cell = std::sync::OnceLock::new();
            let result = if let Some(items) = val_items {
                let value = Value::Array(items);
                let _ = value_cell.set(value.clone());
                (Vec::new(), Some(value))
            } else {
                (raw, None)
            };
            let entry = Arc::new(CachedNextBlockValidators {
                view,
                raw: raw_arc,
                value: value_cell,
            });
            let previous = server.next_block_validators.write().replace(entry);
            drop(previous);
            return Ok(result);
        }

        if let Some(items) = val_items {
            Ok((Vec::new(), Some(Value::Array(items))))
        } else {
            Ok((raw, None))
        }
    }

    fn get_next_block_validators(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let (_, value) = Self::execute_get_next_block_validators(server, true)?;
        Ok(value.expect("need_value=true always returns Some(Value)"))
    }

    fn get_next_block_validators_raw(
        server: &RpcServer,
        _params: &[Value],
    ) -> Result<Vec<u8>, RpcError> {
        let (raw, _) = Self::execute_get_next_block_validators(server, false)?;
        Ok(raw)
    }

    fn get_candidates_script() -> &'static [u8] {
        static SCRIPT: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        SCRIPT
            .get_or_init(|| {
                let mut script = neo_vm::ScriptBuilder::new();
                script.emit_opcode(neo_vm::OpCode::NEWARRAY0);
                crate::rpc_helpers::emit_contract_invocation(
                    &mut script,
                    &NeoToken::contract_hash(),
                    "getCandidates",
                    CallFlags::ALL,
                )
                .expect("static NeoToken.getCandidates invocation script");
                script.into_array()
            })
            .as_slice()
    }

    fn execute_get_candidates(
        server: &RpcServer,
        need_value: bool,
    ) -> Result<(Vec<u8>, Option<Value>), RpcError> {
        use crate::rpc_server_tokens_tracker::canonical_native_deployment;
        use crate::tokens_tracker::trackers::tracker_base::{BalanceContext, TrackerBase};
        use neo_storage::persistence::data_cache::DataCacheConfig;
        use neo_vm::{StackItem, VmState};

        let system = server.system();
        let settings = system.settings();
        let snapshot = system.store().try_snapshot().map_err(internal_error)?;
        let gas = server.settings().max_gas_invoke;
        // Policy, votes and committee can all change at the same height.
        // Reuse only a successful result from this exact pinned store view.
        let view = snapshot.pinned_rpc_view();
        if let Some(view) = view {
            let hit = server
                .candidates
                .read()
                .as_ref()
                .filter(|entry| entry.view == view && entry.gas == gas)
                .cloned();
            if let Some(hit) = hit {
                drop(snapshot);
                return if need_value {
                    Ok((Vec::new(), Some(hit.value())))
                } else {
                    Ok((hit.raw.to_vec(), None))
                };
            }
        }

        // v3.11.6 invokes the native contract with MaxGasInvoke. A direct
        // storage read bypasses the invocation budget and contract policy.
        let store = StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                ..DataCacheConfig::default()
            },
        );
        let failed = || RpcError::internal_server_error().with_data("Can't get candidates.");
        let context = BalanceContext::new(store.data_cache());
        let block = context.block(settings).ok_or_else(failed)?;
        let script = Self::get_candidates_script();
        let neo_hash = NeoToken::contract_hash();
        let engine = if let Some(native) =
            canonical_native_deployment(server, store.data_cache(), &neo_hash)
        {
            TrackerBase::run_native_metadata(
                store.data_cache(),
                block,
                settings,
                gas,
                script.to_vec(),
                native,
            )
            .map_err(|_| failed())?
        } else {
            TrackerBase::run_script_allow_fault(
                store.data_cache(),
                Some(block),
                settings,
                gas,
                script,
                None,
            )
            .map_err(|_| failed())?
        };
        // An empty VM stack skips validator lookup. A returned empty array
        // still requires a valid committee.
        let stack = engine.result_stack();
        if stack.is_empty() {
            return if need_value {
                Ok((Vec::new(), Some(Value::Array(Vec::new()))))
            } else {
                Ok((b"[]".to_vec(), None))
            };
        }
        let validators_failed =
            || RpcError::internal_server_error().with_data("Can't get next block validators");
        let StackItem::Array(entries) = stack.peek(0).map_err(|_| validators_failed())?.clone()
        else {
            return Err(validators_failed());
        };
        let halted = engine.state() == VmState::HALT;
        drop(engine);
        let committee = Self::stored_committee(&store).ok_or_else(validators_failed)?;
        drop(store);

        let validators_count = settings.validators_count as usize;
        let active_validators = &committee[..committee.len().min(validators_count)];

        let (raw, value_opt) = entries.with_items(|rows| {
            const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
            let mut raw = Vec::with_capacity(rows.len() * 116 + 2);
            raw.push(b'[');
            let mut val_items = need_value.then(|| Vec::with_capacity(rows.len()));
            for (idx, row) in rows.iter().enumerate() {
                let StackItem::Struct(fields) = row else {
                    return Err(validators_failed());
                };
                fields.with_items(|fields| {
                    let [StackItem::ByteString(key), StackItem::Integer(votes), ..] = fields else {
                        return Err(validators_failed());
                    };
                    let active = active_validators
                        .iter()
                        .any(|point| point.as_bytes() == key.as_slice());
                    if idx > 0 {
                        raw.push(b',');
                    }
                    // Insertion key order matches C# v3.11.6 and `serde_json` `preserve_order`.
                    raw.extend_from_slice(b"{\"publickey\":\"");
                    for &byte in key.as_slice() {
                        raw.push(HEX_LOWER[(byte >> 4) as usize]);
                        raw.push(HEX_LOWER[(byte & 0x0f) as usize]);
                    }
                    raw.extend_from_slice(b"\",\"votes\":\"");
                    write!(raw, "{votes}").map_err(|_| validators_failed())?;
                    raw.extend_from_slice(if active {
                        b"\",\"active\":true}"
                    } else {
                        b"\",\"active\":false}"
                    });

                    if let Some(items) = val_items.as_mut() {
                        items.push(json!({
                            "publickey": Hex::encode(key.as_slice()),
                            "votes": votes.to_string(),
                            "active": active,
                        }));
                    }
                    Ok(())
                })?;
            }
            raw.push(b']');
            Ok((raw, val_items.map(Value::Array)))
        })?;

        if let Some(view) = view
            && halted
        {
            let value_cell = std::sync::OnceLock::new();
            if let Some(ref value) = value_opt {
                let _ = value_cell.set(value.clone());
            }
            let entry = Arc::new(CachedCandidates {
                view,
                gas,
                raw: Arc::from(raw.as_slice()),
                value: value_cell,
            });
            let previous = server.candidates.write().replace(entry);
            drop(previous);
        }
        Ok((raw, value_opt))
    }

    fn get_candidates(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        let (_, value) = Self::execute_get_candidates(server, true)?;
        Ok(value.expect("need_value=true always returns Some(Value)"))
    }

    fn get_candidates_raw(server: &RpcServer, _params: &[Value]) -> Result<Vec<u8>, RpcError> {
        let (raw, _) = Self::execute_get_candidates(server, false)?;
        Ok(raw)
    }

    fn transaction_height_val(server: &RpcServer, params: &[Value]) -> Result<u32, RpcError> {
        let hash = required_read_hash(params, 0, "hash")?;
        let store = Self::point_read_store(&server.system())?;
        let ledger = LedgerContract::new();
        let state = ledger
            .get_transaction_confirmation(&store, &hash)
            .map_err(internal_error)?
            .ok_or_else(RpcError::unknown_transaction)?;
        Ok(state.block_index)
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

    fn stored_committee(store: &StoreCache) -> Option<Arc<[ECPoint]>> {
        const PREFIX_COMMITTEE: u8 = 0x0e;
        const MAX_CACHED_COMMITTEE_BYTES: usize = 2 * 1024;
        static CACHE: parking_lot::RwLock<Option<CachedCommittee>> = parking_lot::RwLock::new(None);

        // Cache only the ordered public keys. The committee bytes are read on every
        // call, and each node applies its own validator limit and candidate votes.
        let item = store.get(&StorageKey::create(NeoToken::ID, PREFIX_COMMITTEE))?;
        let bytes = item.value();
        if bytes.len() > MAX_CACHED_COMMITTEE_BYTES {
            return Self::decode_committee(bytes);
        }
        let cached = CACHE.try_read().and_then(|slot| slot.clone());
        if let Some(cached) = cached
            && cached.bytes.as_ref() == bytes
        {
            return Some(cached.members);
        }
        let members = Self::decode_committee(bytes)?;
        let entry = CachedCommittee {
            bytes: item.as_shared_arc().unwrap_or_else(|| Arc::from(bytes)),
            members: Arc::clone(&members),
        };
        let previous = CACHE.try_write().and_then(|mut slot| slot.replace(entry));
        drop(previous);
        Some(members)
    }

    // C# CachedCommittee decodes every row before taking the first N validators.
    // RPC must not recompute a missing or invalid committee from candidates.
    fn decode_committee(bytes: &[u8]) -> Option<Arc<[ECPoint]>> {
        let value = BinarySerializer::deserialize_stack_value(bytes).ok()?;
        let (StackValue::Array(rows) | StackValue::Struct(rows)) = value else {
            return None;
        };
        let mut members = Vec::with_capacity(rows.len());
        for row in rows {
            let StackValue::Struct(fields) = row else {
                return None;
            };
            let (StackValue::ByteString(bytes) | StackValue::Buffer(bytes)) = fields.first()?
            else {
                return None;
            };
            if bytes.len() != 33 || fields.get(1)?.to_bigint().is_none() {
                return None;
            }
            members.push(ECPoint::decode_compressed_with_curve(ECCurve::Secp256r1, bytes).ok()?);
        }
        Some(members.into())
    }

    fn get_committee_cached(server: &RpcServer) -> Result<Arc<CachedCommitteeJson>, RpcError> {
        use neo_storage::persistence::data_cache::DataCacheConfig;
        const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

        let system = server.system();
        let snapshot = system.store().try_snapshot().map_err(internal_error)?;
        let view = snapshot.pinned_rpc_view();
        if let Some(view) = view
            && let Some(hit) = server
                .committee
                .try_read()
                .and_then(|slot| slot.as_ref().filter(|cached| cached.view == view).cloned())
        {
            drop(snapshot);
            return Ok(hit);
        }
        let store = StoreCache::new_from_snapshot_with_config(
            snapshot,
            DataCacheConfig {
                enable_hot_key_cache: false,
                track_reads_in_write_cache: false,
                ..DataCacheConfig::default()
            },
        );
        let members = Self::stored_committee(&store).ok_or_else(|| {
            RpcError::internal_server_error().with_data("committee not available")
        })?;
        drop(store);
        let mut committee: Vec<_> = members.iter().collect();
        committee.sort_unstable();
        let mut raw = Vec::with_capacity(committee.len() * 69 + 2);
        raw.push(b'[');
        for (idx, point) in committee.into_iter().enumerate() {
            if idx > 0 {
                raw.push(b',');
            }
            raw.push(b'"');
            for &b in point.as_bytes() {
                raw.push(HEX_LOWER[(b >> 4) as usize]);
                raw.push(HEX_LOWER[(b & 0x0f) as usize]);
            }
            raw.push(b'"');
        }
        raw.push(b']');
        let entry = Arc::new(CachedCommitteeJson {
            view: view.unwrap_or((0, 0)),
            raw: raw.into(),
            value: std::sync::OnceLock::new(),
        });
        if view.is_some()
            && let Some(mut slot) = server.committee.try_write()
        {
            *slot = Some(Arc::clone(&entry));
        }
        Ok(entry)
    }

    fn get_committee(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
        Ok(Self::get_committee_cached(server)?.value())
    }

    fn get_committee_raw(server: &RpcServer, _params: &[Value]) -> Result<Vec<u8>, RpcError> {
        Ok(Self::get_committee_cached(server)?.raw.to_vec())
    }

    fn parse_block_identifier(params: &[Value]) -> Result<RpcBlockHashOrIndex, RpcError> {
        let value = required_read_param(params, 0, "blockHashOrIndex")?;
        match value {
            Value::String(text) => RpcBlockHashOrIndex::try_parse(text),
            // Equivalent to uint.TryParse(JNumber.AsString()) without formatting.
            Value::Number(number) => number
                .as_f64()
                .filter(|n| n.fract() == 0.0)
                .and_then(|n| n.to_u32())
                .map(RpcBlockHashOrIndex::from_index),
            _ => None,
        }
        .ok_or_else(|| invalid_read_value("Invalid block hash or index format", value))
    }

    fn block_position(
        ledger: &LedgerContract,
        store: &StoreCache,
        index: u32,
        verbose: bool,
    ) -> Result<Option<BlockPosition>, RpcError> {
        if !verbose {
            return Ok(None);
        }
        let current_index = ledger.current_index(store).map_err(internal_error)?;
        let next_hash = match index.checked_add(1) {
            Some(next) => ledger
                .get_block_hash_by_index(store, next)
                .map_err(internal_error)?,
            None => None,
        };
        Ok(Some(BlockPosition {
            current_index,
            next_hash,
        }))
    }

    fn stored_header(store: &StoreCache, hash: &UInt256) -> Result<Option<Header>, RpcError> {
        let key = StorageKey::create_with_uint256(LedgerContract::ID, PREFIX_BLOCK, hash);
        store
            .get(&key)
            .map(|item| Self::decode_stored_header(item.value()))
            .transpose()
    }

    /// Match `TrimmedBlock` decoding, including its count limit and tolerance
    /// for trailing bytes. Each `UInt256` accepts any fixed-width byte sequence,
    /// so checking the whole slice avoids allocating hashes just to discard them.
    pub(crate) fn decode_stored_header(bytes: &[u8]) -> Result<Header, RpcError> {
        let mut reader = MemoryReader::new(bytes);
        let header = Header::deserialize(&mut reader).map_err(internal_error)?;
        let count = reader
            .read_var_int(u64::from(u16::MAX))
            .map_err(internal_error)?;
        let count = usize::try_from(count).map_err(internal_error)?;
        reader
            .read_bytes_ref(count * UINT256_SIZE)
            .map_err(internal_error)?;
        Ok(header)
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
        Self::stored_header(store, &hash)?.ok_or_else(RpcError::unknown_block)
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
        json.insert(
            "confirmations".to_string(),
            json!(confirmations(current_index, header.index())),
        );
        if let Some(hash) = next_hash {
            json.insert("nextblockhash".to_string(), Value::String(hash.to_string()));
        }
        json
    }

    // ParameterConverter rejects a missing or empty selector before the other
    // arguments. Name resolution waits until required keys and start are bound.
    fn contract_parameter(params: &[Value]) -> Result<&Value, RpcError> {
        let value = required_read_param(params, 0, "contractNameOrHashOrId")?;
        if value.as_str() == Some("") {
            return Err(invalid_read_value(
                "Invalid contract hash or id format",
                value,
            ));
        }
        Ok(value)
    }

    fn contract_lookup(value: &Value) -> Result<ContractLookup, RpcError> {
        const INVALID: &str = "Invalid contract hash or name";
        if let Some(text) = value.as_str() {
            if let Ok(id) = trim_number_text(text).parse::<i32>() {
                return Ok(ContractLookup::Id(id));
            }
            // Only IDs use numeric whitespace rules. Hashes must match the original text.
            let width = UINT160_SIZE * 2;
            if (text.len() == width || text.len() == width + 2)
                && let Ok(hash) = UInt160::parse(text)
            {
                return Ok(ContractLookup::Hash(hash));
            }
            return native_name::lookup(text)
                .map(ContractLookup::Hash)
                .ok_or_else(|| invalid_read_text(INVALID, text));
        }
        // int.TryParse(token.AsString()) accepts integral JSON numbers, including -0.
        value
            .as_f64()
            .filter(|n| n.fract() == 0.0)
            .and_then(|n| n.to_i32())
            .map(ContractLookup::Id)
            .ok_or_else(|| invalid_read_value(INVALID, value))
    }

    fn load_contract_state(
        store: &StoreCache,
        lookup: ContractLookup,
    ) -> Result<Option<ContractState>, RpcError> {
        match lookup {
            ContractLookup::Id(id) => {
                ContractManagement::get_contract_by_id_from_store_cache(store, id)
            }
            ContractLookup::Hash(hash) => {
                ContractManagement::get_contract_from_store_cache(store, &hash)
            }
        }
        .map_err(internal_error)
    }

    #[cfg(test)]
    fn resolve_contract_id(
        server: &RpcServer,
        store: &StoreCache,
        lookup: ContractLookup,
    ) -> Result<i32, RpcError> {
        Self::resolve_contract_id_in_view(server, store, None, lookup)
    }

    fn resolve_contract_id_in_view(
        server: &RpcServer,
        store: &StoreCache,
        view: Option<(usize, u64)>,
        lookup: ContractLookup,
    ) -> Result<i32, RpcError> {
        let hash = match lookup {
            ContractLookup::Id(id) => return Ok(id),
            ContractLookup::Hash(hash) => hash,
        };
        if let Some(view) = view
            && let Some(id) = server.storage_contract_ids.try_read().and_then(|guard| {
                guard
                    .as_ref()
                    .filter(|cached| cached.view == view)
                    .and_then(|cached| cached.entries.get(&hash).copied())
            })
        {
            return Ok(id);
        }
        // As in ContractManagement::get_contract_from_store_cache, always read this
        // snapshot's full deployment. A rollback can change it at the same height.
        let key = StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, &hash);
        let item = store
            .get(&key)
            .filter(|item| !item.value().is_empty())
            .ok_or_else(RpcError::unknown_contract)?;
        let bytes = item.value();
        let cacheable = bytes.len() <= MAX_CACHED_CONTRACT_BYTES;
        if view.is_none() && cacheable {
            let cached = server
                .storage_contract_id
                .try_read()
                .and_then(|slot| slot.as_ref().filter(|entry| entry.hash == hash).cloned());
            if let Some(cached) = cached
                && cached.bytes.as_ref() == bytes
            {
                return Ok(cached.id);
            }
        }
        let id = ContractManagement::deserialize_contract_state(bytes)
            .map_err(internal_error)?
            .id;
        if let Some(view) = view
            && let Some(mut guard) = server.storage_contract_ids.try_write()
        {
            let cache = if guard.as_ref().is_some_and(|existing| existing.view == view) {
                guard.as_mut().expect("verified Some")
            } else {
                guard.insert(CachedStorageContractIds {
                    view,
                    entries: std::collections::HashMap::new(),
                })
            };
            if cache.entries.len() < MAX_VIEW_CACHED_STORAGE_CONTRACT_IDS
                || cache.entries.contains_key(&hash)
            {
                cache.entries.insert(hash, id);
            }
        }
        if cacheable && let Some(bytes) = item.as_shared_arc() {
            let entry = CachedContractId { hash, bytes, id };
            let previous = server
                .storage_contract_id
                .try_write()
                .and_then(|mut slot| slot.replace(entry));
            drop(previous); // Release the old allocation outside the lock.
        }
        Ok(id)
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

struct Base64Json<'a>(&'a [u8]);

impl Serialize for Base64Json<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.len() <= 192 {
            let mut buf = [0u8; 256];
            let written = STANDARD
                .encode_slice(self.0, &mut buf)
                .expect("256 bytes fits up to 192 raw bytes in Base64");
            let text = std::str::from_utf8(&buf[..written]).expect("base64 is ASCII");
            return serializer.serialize_str(text);
        }
        serializer.serialize_str(&Base64::encode(self.0))
    }
}

struct HexJson<'a>(&'a [u8]);

impl Serialize for HexJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0.len() <= 64 {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut buf = [0u8; 128];
            for (idx, &byte) in self.0.iter().enumerate() {
                buf[idx * 2] = HEX[(byte >> 4) as usize];
                buf[idx * 2 + 1] = HEX[(byte & 0x0F) as usize];
            }
            let text = std::str::from_utf8(&buf[..self.0.len() * 2]).expect("hex is ASCII");
            return serializer.serialize_str(text);
        }
        serializer.serialize_str(&Hex::encode(self.0))
    }
}

#[derive(Serialize)]
struct RpcWitness<'a> {
    invocation: Base64Json<'a>,
    verification: Base64Json<'a>,
}

impl<'a> RpcWitness<'a> {
    fn new(witness: &'a neo_protocol::payloads::Witness) -> Self {
        Self {
            invocation: Base64Json(witness.invocation_script()),
            verification: Base64Json(witness.verification_script()),
        }
    }
}

struct RpcAllowedGroups<'a>(&'a [ECPoint]);

impl Serialize for RpcAllowedGroups<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|group| HexJson(group.as_bytes())))
    }
}

struct RpcAllowedContracts<'a>(&'a [UInt160]);

impl Serialize for RpcAllowedContracts<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(DisplayJson))
    }
}

struct RpcWitnessRules<'a>(&'a [neo_primitives::codec::WitnessRule]);

impl Serialize for RpcWitnessRules<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.0
                .iter()
                .map(neo_primitives::codec::WitnessRule::to_json),
        )
    }
}

#[derive(Serialize)]
struct RpcSigner<'a> {
    account: DisplayJson<'a, UInt160>,
    scopes: DisplayJson<'a, neo_primitives::WitnessScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowedcontracts: Option<RpcAllowedContracts<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowedgroups: Option<RpcAllowedGroups<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rules: Option<RpcWitnessRules<'a>>,
}

impl<'a> RpcSigner<'a> {
    fn new(signer: &'a neo_protocol::payloads::Signer) -> Self {
        use neo_primitives::WitnessScope;
        let scopes = signer.scopes;
        Self {
            account: DisplayJson(&signer.account),
            scopes: DisplayJson(&signer.scopes),
            allowedcontracts: scopes
                .contains(WitnessScope::CUSTOM_CONTRACTS)
                .then_some(RpcAllowedContracts(&signer.allowed_contracts)),
            allowedgroups: scopes
                .contains(WitnessScope::CUSTOM_GROUPS)
                .then_some(RpcAllowedGroups(&signer.allowed_groups)),
            rules: scopes
                .contains(WitnessScope::WITNESS_RULES)
                .then_some(RpcWitnessRules(&signer.rules)),
        }
    }
}

struct RpcTxAttr<'a>(&'a neo_protocol::payloads::TransactionAttribute);

impl Serialize for RpcTxAttr<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use neo_protocol::payloads::TransactionAttribute;
        use serde::ser::SerializeMap;

        match self.0 {
            TransactionAttribute::HighPriority => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("type", &DisplayValJson(self.0.type_id()))?;
                map.end()
            }
            TransactionAttribute::OracleResponse(attr) => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", &DisplayValJson(self.0.type_id()))?;
                map.serialize_entry("id", &attr.id)?;
                map.serialize_entry("code", &DisplayJson(&attr.code))?;
                map.serialize_entry("result", &Base64Json(&attr.result))?;
                map.end()
            }
            TransactionAttribute::NotValidBefore(attr) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", &DisplayValJson(self.0.type_id()))?;
                map.serialize_entry("height", &attr.height)?;
                map.end()
            }
            TransactionAttribute::Conflicts(attr) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", &DisplayValJson(self.0.type_id()))?;
                map.serialize_entry("hash", &DisplayJson(&attr.hash))?;
                map.end()
            }
            TransactionAttribute::NotaryAssisted(attr) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", &DisplayValJson(self.0.type_id()))?;
                map.serialize_entry("nkeys", &attr.nkeys)?;
                map.end()
            }
        }
    }
}

struct DisplayValJson<T: std::fmt::Display>(T);

impl<T: std::fmt::Display> Serialize for DisplayValJson<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

struct RpcSigners<'a>(&'a [neo_protocol::payloads::Signer]);

impl Serialize for RpcSigners<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(RpcSigner::new))
    }
}

struct RpcTxAttrs<'a>(&'a [neo_protocol::payloads::TransactionAttribute]);

impl Serialize for RpcTxAttrs<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(RpcTxAttr))
    }
}

struct RpcWitnesses<'a>(&'a [neo_protocol::payloads::Witness]);

impl Serialize for RpcWitnesses<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(RpcWitness::new))
    }
}

#[derive(Serialize)]
struct RpcTx<'a> {
    hash: DisplayValJson<UInt256>,
    size: usize,
    version: u8,
    nonce: u32,
    sender: Option<String>,
    sysfee: DisplayValJson<i64>,
    netfee: DisplayValJson<i64>,
    validuntilblock: u32,
    signers: RpcSigners<'a>,
    attributes: RpcTxAttrs<'a>,
    script: Base64Json<'a>,
    witnesses: RpcWitnesses<'a>,
}

impl<'a> RpcTx<'a> {
    fn new(tx: &'a Transaction, settings: &ProtocolSettings) -> Self {
        Self {
            hash: DisplayValJson(tx.hash()),
            size: tx.size(),
            version: tx.version(),
            nonce: tx.nonce(),
            sender: tx
                .sender()
                .map(|account| account.to_address_with_version(settings.address_version)),
            sysfee: DisplayValJson(tx.system_fee()),
            netfee: DisplayValJson(tx.network_fee()),
            validuntilblock: tx.valid_until_block(),
            signers: RpcSigners(tx.signers()),
            attributes: RpcTxAttrs(tx.attributes()),
            script: Base64Json(tx.script()),
            witnesses: RpcWitnesses(tx.witnesses()),
        }
    }
}

#[derive(Serialize)]
struct RpcTxVerbose<'a> {
    #[serde(flatten)]
    tx: RpcTx<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmations: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blockhash: Option<DisplayJson<'a, UInt256>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocktime: Option<u64>,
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
    witnesses: [RpcWitness<'a>; 1],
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
            witnesses: [RpcWitness::new(&header.witness)],
            confirmations: confirmations(current_index, header.index()),
            nextblockhash: next_hash.map(DisplayJson),
        }
    }
}

#[derive(Serialize)]
struct RpcBlockFields<'a> {
    #[serde(flatten)]
    header: RpcHeaderFields<'a>,
    tx: RpcTransactions<'a>,
}

struct RpcTransactions<'a> {
    transactions: &'a [Transaction],
    settings: &'a ProtocolSettings,
}

impl Serialize for RpcTransactions<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.transactions
                .iter()
                .map(|tx| RpcTx::new(tx, self.settings)),
        )
    }
}

#[inline]
fn json_u32(value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    let _ = write!(&mut out, "{value}");
    out
}

#[inline]
fn json_hash(hash: UInt256) -> Vec<u8> {
    let mut out = Vec::with_capacity(UINT256_SIZE * 2 + 4);
    write_json_hashes(&mut out, &[hash]);
    out
}

/// Match UInt256::to_hex_string (display each little-endian hash reversed)
/// with one Hex allocation per batch and a 1 KiB input buffer.
fn write_json_hashes(out: &mut Vec<u8>, hashes: &[UInt256]) {
    const BATCH: usize = 32;
    if hashes.is_empty() {
        return;
    }
    let start = out.len();
    let mut bytes = [[0u8; UINT256_SIZE]; BATCH];
    for group in hashes.chunks(BATCH) {
        for (dst, hash) in bytes.iter_mut().zip(group) {
            *dst = hash.as_bytes();
            dst.reverse();
        }
        let text = Hex::encode(bytes[..group.len()].as_flattened());
        let (encoded_hashes, remainder) = text.as_bytes().as_chunks::<{ UINT256_SIZE * 2 }>();
        debug_assert!(remainder.is_empty());
        for hash in encoded_hashes {
            if out.len() != start {
                out.push(b',');
            }
            out.extend_from_slice(b"\"0x");
            out.extend_from_slice(hash);
            out.push(b'"');
        }
    }
}

#[inline]
fn json_base64_string(bytes: Vec<u8>) -> Result<Vec<u8>, RpcError> {
    // Standard padded Base64 needs no JSON escaping. Encode directly between quotes.
    let len = bytes.len().div_ceil(3) * 4;
    let mut out = vec![b'"'; len + 2];
    STANDARD
        .encode_slice(bytes, &mut out[1..=len])
        .map_err(internal_error)?;
    Ok(out)
}

fn contract_state_to_json(contract: &ContractState) -> Value {
    // Serialize directly into the strict parser's input. Keep its depth, size
    // and member checks and the same error mapping as ContractManifest::to_json.
    let manifest = serde_json::to_vec(&contract.manifest)
        .map_err(|err| neo_execution::CoreError::serialization(err.to_string()).to_string())
        .and_then(|bytes| {
            neo_primitives::codec::json::parse_strict_bytes_default(&bytes, 128)
                .map_err(|err| err.to_string())
        });
    let manifest_jtoken = match manifest {
        Ok(value) => value,
        Err(err) => return json!({ "error": err }),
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
                    Value::String(neo_execution::method_token::call_flags_to_string(
                        token.call_flags,
                    )),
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

mod native_name;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod call_flags_tests {
    use super::*;

    #[test]
    fn contract_json_formats_composite_call_flags() {
        let cases = [
            (0x07u8, "WriteStates, ReadOnly"),
            (0x0bu8, "States, AllowNotify"),
            (0x0du8, "ReadOnly, AllowNotify"),
        ];
        for (bits, expected) in cases {
            let flags = CallFlags::from_bits(bits).unwrap();
            let mut contract = ContractState::default();
            contract.nef.tokens.push(
                neo_execution::method_token::MethodToken::new(
                    UInt160::zero(),
                    "test".to_string(),
                    0,
                    false,
                    flags,
                )
                .unwrap(),
            );
            let json = contract_state_to_json(&contract);
            assert_eq!(json["nef"]["tokens"][0]["callflags"], expected);
        }
    }

    #[test]
    fn rpc_tx_matches_to_json_parity() {
        use neo_primitives::WitnessScope;
        use neo_primitives::codec::{WitnessCondition, WitnessRule, WitnessRuleAction};
        use neo_protocol::payloads::{
            Conflicts, NotValidBefore, NotaryAssisted, OracleResponse, OracleResponseCode, Signer,
            TransactionAttribute, Witness,
        };

        let settings = ProtocolSettings::default();
        let empty = Transaction::new();
        let empty_raw: Value =
            serde_json::from_slice(&serde_json::to_vec(&RpcTx::new(&empty, &settings)).unwrap())
                .unwrap();
        assert_eq!(empty_raw, empty.to_json(&settings));

        let mut tx = Transaction::new();
        tx.set_version(0);
        tx.set_nonce(42);
        tx.set_system_fee(1_234_567);
        tx.set_network_fee(89_012);
        tx.set_valid_until_block(100);
        tx.set_script(vec![0x01; 210]);
        let group_bytes =
            Hex::decode("036b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296")
                .unwrap();
        let group =
            ECPoint::decode_compressed_with_curve(ECCurve::Secp256r1, &group_bytes).unwrap();
        let mut signer = Signer::new(
            UInt160::from([0x11; 20]),
            WitnessScope::CALLED_BY_ENTRY
                | WitnessScope::CUSTOM_CONTRACTS
                | WitnessScope::CUSTOM_GROUPS
                | WitnessScope::WITNESS_RULES,
        );
        signer.allowed_contracts = vec![UInt160::from([0x22; 20])];
        signer.allowed_groups = vec![group];
        signer.rules = vec![WitnessRule::new(
            WitnessRuleAction::Allow,
            WitnessCondition::CalledByEntry,
        )];
        tx.set_signers(vec![signer]);
        tx.set_attributes(vec![
            TransactionAttribute::HighPriority,
            TransactionAttribute::OracleResponse(OracleResponse::new(
                9,
                OracleResponseCode::NotFound,
                vec![1, 2, 3],
            )),
            TransactionAttribute::NotValidBefore(NotValidBefore::new(7)),
            TransactionAttribute::Conflicts(Conflicts::new(UInt256::from([0xAA; 32]))),
            TransactionAttribute::NotaryAssisted(NotaryAssisted::new(2)),
        ]);
        tx.set_witnesses(vec![Witness::new_with_scripts(
            vec![0x0C, 0x01, 0x02],
            vec![0x41, 0x9E],
        )]);

        let raw: Value =
            serde_json::from_slice(&serde_json::to_vec(&RpcTx::new(&tx, &settings)).unwrap())
                .unwrap();
        assert_eq!(raw, tx.to_json(&settings));

        let block_hash = UInt256::from([0x55; 32]);
        let mut expected_verbose = tx.to_json(&settings);
        let obj = expected_verbose.as_object_mut().unwrap();
        obj.insert("confirmations".to_string(), json!(5));
        obj.insert("blockhash".to_string(), json!(block_hash.to_string()));
        obj.insert("blocktime".to_string(), json!(999_999u64));
        let verbose_raw: Value = serde_json::from_slice(
            &serde_json::to_vec(&RpcTxVerbose {
                tx: RpcTx::new(&tx, &settings),
                confirmations: Some(5),
                blockhash: Some(DisplayJson(&block_hash)),
                blocktime: Some(999_999),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(verbose_raw, expected_verbose);
    }
}
