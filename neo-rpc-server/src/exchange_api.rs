//! Exchange-oriented atomic read endpoints for deposit scanning and withdrawal lifecycle tracking.
//!
//! Exposed via REST v1 (`/api/v1/blocks/{id}/applicationlogs`,
//! `/api/v1/blocks/{id}/transfers`, `/api/v1/transactions/{hash}/status`) and
//! opt-in `experimental_*` JSON-RPC methods without modifying any standard
//! Neo N3 C# `v3.11.6` RPC semantics.

use crate::application_logs::ApplicationLogsService;
use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    address_hash, decode_read_base64, expect_hex_hash_param, internal_error, invalid_params,
};
use crate::rpc_server::RpcServer;
use neo_cryptography::Hex;
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::ledger::validation::{TransactionVerificationContext, verify_transaction};
use neo_execution::native::ledger_contract::{HashOrIndex, LedgerContract};
use neo_execution::native::{ContractManagement, GasToken, NeoToken, PolicyContract};
use neo_primitives::{CallFlags, TriggerType, UInt160, UInt256, VerifyResult};
use neo_protocol::Hardfork;
use neo_protocol::payloads::transaction::{MAX_TRANSACTION_SIZE, Transaction};
use neo_storage::persistence::StoreCache;
use neo_vm::VmState;
use neo_wallets::Helper as WalletHelper;
use num_bigint::{BigInt, Sign};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const MAX_BIGINT_BYTES: usize = 32;
/// Maximum inclusive block span permitted in one `/api/v1/blocks/transfers` range query.
pub(crate) const MAX_TRANSFER_RANGE_BLOCKS: u32 = 64;
/// Maximum addresses permitted in one `/api/v1/reconcile/balances` batch query.
pub(crate) const MAX_BATCH_BALANCE_ADDRESSES: usize = 200;
/// Maximum listed-asset script hashes accepted in one transfer whitelist filter.
const MAX_ASSET_FILTER_ENTRIES: usize = 64;
/// Maximum verified mempool transactions sampled for fee-per-byte percentile estimation.
const MAX_FEE_SAMPLE_TXS: usize = 512;
/// Default `ValidUntilBlock` headroom recommended to offline withdrawal signers (~50 minutes).
const DEFAULT_RECOMMENDED_VUB_DELTA: u32 = 200;

/// Resolves a block identifier parameter (u32 height or `0x`-prefixed hash)
/// into a [`HashOrIndex`].
fn parse_block_id_param(params: &[Value]) -> Result<HashOrIndex, RpcError> {
    let raw = params
        .first()
        .ok_or_else(|| invalid_params("block hash or index required"))?;
    match raw {
        Value::Number(num) => {
            let idx = num
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| invalid_params("block index must be an unsigned 32-bit integer"))?;
            Ok(HashOrIndex::Index(idx))
        }
        Value::String(text) => {
            let trimmed = text.trim();
            if let Ok(idx) = trimmed.parse::<u32>() {
                return Ok(HashOrIndex::Index(idx));
            }
            let hash = UInt256::parse(trimmed)
                .map_err(|_| invalid_params("invalid block hash or index"))?;
            Ok(HashOrIndex::Hash(hash))
        }
        _ => Err(invalid_params(
            "block identifier must be a height integer or block hash string",
        )),
    }
}

struct AtomicBlockLogsBundle {
    block_hash: UInt256,
    block_index: u32,
    block_time: u64,
    confirmations: u64,
    state_root_validated: Option<bool>,
    address_version: u8,
    block_log: Value,
    tx_logs: Vec<(UInt256, Value)>,
}

fn load_atomic_block_logs(
    server: &RpcServer,
    params: &[Value],
) -> Result<AtomicBlockLogsBundle, RpcError> {
    let target = parse_block_id_param(params)?;
    let system = server.system();
    let logs_service = system
        .get_service::<ApplicationLogsService>()
        .map_err(|e| internal_error(e.to_string()))?
        .ok_or_else(|| {
            RpcError::method_not_found().with_data("ApplicationLogs service not available")
        })?;
    if logs_service.is_disabled() {
        return Err(internal_error(
            "ApplicationLogs service is disabled after an indexing error",
        ));
    }

    // 1. Single chain snapshot using TrimmedBlock (header + tx hashes only;
    // avoids loading & deserializing full transaction bodies/witnesses from MDBX).
    let (block_hash, block_index, block_time, current_index, tx_hashes) = {
        let store_cache = system.try_read_snapshot().map_err(internal_error)?;
        let ledger = LedgerContract::new();
        let resolved_hash = match target {
            HashOrIndex::Hash(hash) => hash,
            HashOrIndex::Index(idx) => ledger
                .get_block_hash_by_index(&store_cache, idx)
                .map_err(internal_error)?
                .ok_or_else(RpcError::unknown_block)?,
        };
        let trimmed = ledger
            .get_trimmed_block(&store_cache, &resolved_hash)
            .map_err(internal_error)?
            .ok_or_else(RpcError::unknown_block)?;
        let current_index = ledger.current_index(&store_cache).map_err(internal_error)?;
        (
            resolved_hash,
            trimmed.header.index(),
            trimmed.header.timestamp(),
            current_index,
            trimmed.hashes,
        )
    };
    let confirmations = u64::from(current_index.saturating_sub(block_index)).saturating_add(1);
    let state_root_validated = system.state_store_typed().ok().flatten().map(|state| {
        let (_, validated) = state.root_indices();
        validated.is_some_and(|validated_idx| block_index <= validated_idx)
    });

    // 2. Single ApplicationLogs snapshot for the block log + every tx log.
    let (block_log_opt, tx_log_entries) = logs_service
        .get_block_and_tx_logs_atomic(&block_hash, &tx_hashes)
        .map_err(internal_error)?;
    let block_log = block_log_opt.ok_or_else(|| {
        internal_error(format!(
            "ApplicationLog missing for block {block_index} ({block_hash})"
        ))
    })?;

    let mut tx_logs = Vec::with_capacity(tx_log_entries.len());
    for (tx_hash, log_opt) in tx_log_entries {
        let log = log_opt.ok_or_else(|| {
            internal_error(format!(
                "ApplicationLog missing for transaction {tx_hash} in block {block_index}"
            ))
        })?;
        tx_logs.push((tx_hash, log));
    }

    Ok(AtomicBlockLogsBundle {
        block_hash,
        block_index,
        block_time,
        confirmations,
        state_root_validated,
        address_version: system.settings().address_version,
        block_log,
        tx_logs,
    })
}

/// Returns the block's `ApplicationLog` and every transaction's `ApplicationLog`
/// from one atomic chain + logs snapshot pair (eliminating `1 + N` RPC calls).
pub(crate) fn get_block_application_logs(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    let bundle = load_atomic_block_logs(server, params)?;
    let transactions: Vec<Value> = bundle
        .tx_logs
        .into_iter()
        .map(|(tx_hash, log)| {
            json!({
                "txid": tx_hash.to_string(),
                "log": log,
            })
        })
        .collect();
    Ok(json!({
        "blockhash": bundle.block_hash.to_string(),
        "index": bundle.block_index,
        "time": bundle.block_time,
        "confirmations": bundle.confirmations,
        "state_root_validated": bundle.state_root_validated,
        "block_log": bundle.block_log,
        "transactions": transactions,
    }))
}

fn decode_optional_hash160(item: &Value) -> Option<Option<UInt160>> {
    let item_type = item.get("type")?.as_str()?;
    match item_type {
        "Any" => Some(None),
        "ByteString" | "Buffer" => {
            let b64 = item.get("value")?.as_str()?;
            let bytes = decode_read_base64(b64)?;
            if bytes.is_empty() {
                return Some(None);
            }
            if bytes.len() != UInt160::LENGTH {
                return None;
            }
            UInt160::from_bytes(&bytes).ok().map(Some)
        }
        _ => None,
    }
}

fn decode_transfer_amount(item: &Value) -> Option<String> {
    let item_type = item.get("type")?.as_str()?;
    let parsed = match item_type {
        "Integer" => {
            let text = item.get("value")?.as_str()?;
            text.parse::<BigInt>().ok()?
        }
        "ByteString" | "Buffer" => {
            let b64 = item.get("value")?.as_str()?;
            let bytes = decode_read_base64(b64)?;
            if bytes.len() > MAX_BIGINT_BYTES {
                return None;
            }
            BigInt::from_signed_bytes_le(&bytes)
        }
        _ => return None,
    };
    // DEPOSafe / NEP-17 & NEP-11 invariant: negative transfer amounts are invalid
    // and must never be surfaced as deposit credits. Zero is valid (e.g. NEO GAS claim).
    if parsed.sign() == Sign::Minus {
        return None;
    }
    Some(parsed.to_string())
}

fn decode_token_id_bytes(item: &Value) -> Option<(String, String)> {
    let item_type = item.get("type")?.as_str()?;
    match item_type {
        "ByteString" | "Buffer" => {
            let b64 = item.get("value")?.as_str()?;
            let bytes = decode_read_base64(b64)?;
            Some((b64.to_string(), format!("0x{}", Hex::encode(&bytes))))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
struct TransferFilter {
    assets: Option<HashSet<UInt160>>,
    address: Option<UInt160>,
    verified_only: bool,
}

impl TransferFilter {
    fn parse(raw: Option<&Value>, address_version: u8) -> Result<Self, RpcError> {
        let Some(value) = raw.filter(|v| !v.is_null()) else {
            return Ok(Self::default());
        };
        let obj = value
            .as_object()
            .ok_or_else(|| invalid_params("transfer filter must be a JSON object"))?;
        let raw_assets = obj.get("asset").or_else(|| obj.get("assets"));
        let assets = match raw_assets.filter(|v| !v.is_null()) {
            None => None,
            Some(Value::String(s)) => {
                let mut set = HashSet::new();
                for part in s.split(',') {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if set.len() >= MAX_ASSET_FILTER_ENTRIES {
                        return Err(invalid_params(format!(
                            "asset filter exceeds maximum of {MAX_ASSET_FILTER_ENTRIES} entries"
                        )));
                    }
                    set.insert(
                        UInt160::parse(trimmed)
                            .map_err(|_| invalid_params("invalid asset script hash filter"))?,
                    );
                }
                (!set.is_empty()).then_some(set)
            }
            Some(Value::Array(arr)) => {
                if arr.len() > MAX_ASSET_FILTER_ENTRIES {
                    return Err(invalid_params(format!(
                        "asset filter exceeds maximum of {MAX_ASSET_FILTER_ENTRIES} entries"
                    )));
                }
                let mut set = HashSet::with_capacity(arr.len());
                for item in arr {
                    let text = item.as_str().ok_or_else(|| {
                        invalid_params("asset filter entries must be UInt160 hex strings")
                    })?;
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    set.insert(
                        UInt160::parse(trimmed)
                            .map_err(|_| invalid_params("invalid asset script hash filter"))?,
                    );
                }
                (!set.is_empty()).then_some(set)
            }
            Some(_) => {
                return Err(invalid_params(
                    "asset filter must be a UInt160 hex string (comma-separated) or array",
                ));
            }
        };
        let address = match obj.get("address").filter(|v| !v.is_null()) {
            None => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(
                address_hash(s.trim(), address_version)
                    .map_err(|_| invalid_params("invalid address filter"))?,
            ),
            Some(Value::String(_)) => None,
            Some(_) => {
                return Err(invalid_params(
                    "address filter must be a Neo N3 address or UInt160 hex string",
                ));
            }
        };
        let verified_only = match obj.get("verified_only").filter(|v| !v.is_null()) {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => true,
                "false" | "0" | "" => false,
                _ => {
                    return Err(invalid_params(
                        "verified_only filter must be a boolean ('true' or 'false')",
                    ));
                }
            },
            Some(_) => return Err(invalid_params("verified_only filter must be a boolean")),
        };
        Ok(Self {
            assets,
            address,
            verified_only,
        })
    }

    fn matches(&self, asset: UInt160, from: Option<UInt160>, to: Option<UInt160>) -> bool {
        if let Some(allowed) = &self.assets
            && !allowed.contains(&asset)
        {
            return false;
        }
        if let Some(expected_addr) = self.address
            && from != Some(expected_addr)
            && to != Some(expected_addr)
        {
            return false;
        }
        true
    }
}

/// Lazily caches on-chain `ContractManagement` manifest `supported_standards`
/// lookups per emitting contract hash so fake-deposit `"Transfer"` notifications
/// from non-standard contracts are flagged (and optionally dropped under
/// `verified_only = true`), while empty blocks and pure native NEO/GAS blocks
/// open **zero** extra MDBX read snapshots.
struct StandardVerifier<'a> {
    system: Option<&'a neo_system::NeoSystem>,
    store: Option<StoreCache>,
    cache: HashMap<UInt160, (bool, bool)>,
}

impl<'a> StandardVerifier<'a> {
    fn new(system: Option<&'a neo_system::NeoSystem>) -> Self {
        Self {
            system,
            store: None,
            cache: HashMap::new(),
        }
    }

    fn supports(&mut self, contract: UInt160, is_nep11: bool) -> bool {
        if contract == NeoToken::contract_hash() || contract == GasToken::contract_hash() {
            return !is_nep11;
        }
        if let Some(&(nep17, nep11)) = self.cache.get(&contract) {
            return if is_nep11 { nep11 } else { nep17 };
        }
        let result = if let Some(system) = self.system {
            if self.store.is_none() {
                self.store = system.try_read_snapshot().ok();
            }
            if let Some(store) = self.store.as_ref()
                && let Ok(Some(state)) =
                    ContractManagement::get_contract_from_store_cache(store, &contract)
            {
                let nep17 = state
                    .manifest
                    .supported_standards
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("NEP-17"));
                let nep11 = state
                    .manifest
                    .supported_standards
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("NEP-11"));
                (nep17, nep11)
            } else {
                (false, false)
            }
        } else {
            (false, false)
        };
        self.cache.insert(contract, result);
        if is_nep11 { result.1 } else { result.0 }
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_halt_transfers_from_log(
    log: &Value,
    txid: Option<&UInt256>,
    address_version: u8,
    filter: &TransferFilter,
    standards: &mut StandardVerifier<'_>,
    nep17_out: &mut Vec<Value>,
    nep11_out: &mut Vec<Value>,
    faulted_tx_count: &mut u64,
) {
    let Some(executions) = log.get("executions").and_then(Value::as_array) else {
        return;
    };
    let txid_value = txid.map_or(Value::Null, |h| Value::String(h.to_string()));

    for (exec_idx, execution) in executions.iter().enumerate() {
        let vmstate = execution
            .get("vmstate")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !vmstate.eq_ignore_ascii_case("HALT") {
            if txid.is_some() {
                *faulted_tx_count = faulted_tx_count.saturating_add(1);
            }
            continue;
        }
        let trigger = execution
            .get("trigger")
            .and_then(Value::as_str)
            .unwrap_or("Application");
        let Some(notifications) = execution.get("notifications").and_then(Value::as_array) else {
            continue;
        };
        for (notif_idx, notif) in notifications.iter().enumerate() {
            if notif.get("eventname").and_then(Value::as_str) != Some("Transfer") {
                continue;
            }
            let Some(asset) = notif.get("contract").and_then(Value::as_str) else {
                continue;
            };
            let Ok(asset_hash) = UInt160::parse(asset) else {
                continue;
            };
            let Some(state) = notif.get("state") else {
                continue;
            };
            if state.get("type").and_then(Value::as_str) != Some("Array") {
                continue;
            }
            let Some(items) = state.get("value").and_then(Value::as_array) else {
                continue;
            };
            if items.len() != 3 && items.len() != 4 {
                continue;
            }
            let Some(from_opt) = decode_optional_hash160(&items[0]) else {
                continue;
            };
            let Some(to_opt) = decode_optional_hash160(&items[1]) else {
                continue;
            };
            let Some(amount) = decode_transfer_amount(&items[2]) else {
                continue;
            };
            if !filter.matches(asset_hash, from_opt, to_opt) {
                continue;
            }
            let is_nep11 = items.len() == 4;
            let asset_standard_verified = standards.supports(asset_hash, is_nep11);
            if filter.verified_only && !asset_standard_verified {
                continue;
            }

            let from_hash = from_opt.map_or(Value::Null, |h| Value::String(h.to_string()));
            let from_address = from_opt.map_or(Value::Null, |h| {
                Value::String(WalletHelper::to_address(&h, address_version))
            });
            let to_hash = to_opt.map_or(Value::Null, |h| Value::String(h.to_string()));
            let to_address = to_opt.map_or(Value::Null, |h| {
                Value::String(WalletHelper::to_address(&h, address_version))
            });

            if !is_nep11 {
                nep17_out.push(json!({
                    "txid": txid_value,
                    "trigger": trigger,
                    "execution_index": exec_idx,
                    "notification_index": notif_idx,
                    "asset": asset,
                    "asset_standard_verified": asset_standard_verified,
                    "from_hash": from_hash,
                    "from_address": from_address,
                    "to_hash": to_hash,
                    "to_address": to_address,
                    "amount": amount,
                }));
            } else if let Some((token_id, token_id_hex)) = decode_token_id_bytes(&items[3]) {
                nep11_out.push(json!({
                    "txid": txid_value,
                    "trigger": trigger,
                    "execution_index": exec_idx,
                    "notification_index": notif_idx,
                    "asset": asset,
                    "asset_standard_verified": asset_standard_verified,
                    "from_hash": from_hash,
                    "from_address": from_address,
                    "to_hash": to_hash,
                    "to_address": to_address,
                    "amount": amount,
                    "token_id": token_id,
                    "token_id_hex": token_id_hex,
                }));
            }
        }
    }
}

/// Returns strictly `HALT`-verified canonical NEP-17 and NEP-11 `Transfer`
/// notifications for a block from one atomic snapshot pair, optionally filtered
/// by listed `asset` whitelist, participant `address`, and on-chain manifest
/// standard compliance (`verified_only`).
pub(crate) fn get_block_transfers(server: &RpcServer, params: &[Value]) -> Result<Value, RpcError> {
    let filter = TransferFilter::parse(params.get(1), server.system().settings().address_version)?;
    let bundle = load_atomic_block_logs(server, params)?;
    let tx_count = bundle.tx_logs.len();
    let mut faulted_tx_count = 0u64;
    let mut nep17_transfers = Vec::new();
    let mut nep11_transfers = Vec::new();
    let system = server.system();
    let mut standards = StandardVerifier::new(Some(system.as_ref()));

    extract_halt_transfers_from_log(
        &bundle.block_log,
        None,
        bundle.address_version,
        &filter,
        &mut standards,
        &mut nep17_transfers,
        &mut nep11_transfers,
        &mut faulted_tx_count,
    );
    for (tx_hash, tx_log) in &bundle.tx_logs {
        extract_halt_transfers_from_log(
            tx_log,
            Some(tx_hash),
            bundle.address_version,
            &filter,
            &mut standards,
            &mut nep17_transfers,
            &mut nep11_transfers,
            &mut faulted_tx_count,
        );
    }
    drop(standards);

    Ok(json!({
        "blockhash": bundle.block_hash.to_string(),
        "index": bundle.block_index,
        "time": bundle.block_time,
        "confirmations": bundle.confirmations,
        "state_root_validated": bundle.state_root_validated,
        "address_version": bundle.address_version,
        "verified_only": filter.verified_only,
        "tx_count": tx_count,
        "faulted_tx_count": faulted_tx_count,
        "nep17_transfers": nep17_transfers,
        "nep11_transfers": nep11_transfers,
    }))
}

fn parse_u32_param(params: &[Value], index: usize, name: &str) -> Result<u32, RpcError> {
    let raw = params
        .get(index)
        .ok_or_else(|| invalid_params(format!("missing required parameter '{name}'")))?;
    match raw {
        Value::Number(n) => n
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| invalid_params(format!("'{name}' must be an unsigned 32-bit integer"))),
        Value::String(s) => s
            .trim()
            .parse::<u32>()
            .map_err(|_| invalid_params(format!("'{name}' must be an unsigned 32-bit integer"))),
        _ => Err(invalid_params(format!(
            "'{name}' must be an unsigned 32-bit integer"
        ))),
    }
}

/// Returns strictly `HALT`-verified canonical NEP-17 and NEP-11 `Transfer`
/// events across an inclusive block height range `from..=to` (capped at
/// [`MAX_TRANSFER_RANGE_BLOCKS`]) from one atomic chain + `ApplicationLogs`
/// snapshot pair.
pub(crate) fn get_block_transfers_range(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    let from = parse_u32_param(params, 0, "from")?;
    let to = parse_u32_param(params, 1, "to")?;
    if to < from {
        return Err(invalid_params("'to' height must be >= 'from' height"));
    }
    let span = to.saturating_sub(from).saturating_add(1);
    if span > MAX_TRANSFER_RANGE_BLOCKS {
        return Err(invalid_params(format!(
            "block range {span} exceeds maximum allowed span of {MAX_TRANSFER_RANGE_BLOCKS}"
        )));
    }

    let system = server.system();
    let address_version = system.settings().address_version;
    let filter = TransferFilter::parse(params.get(2), address_version)?;
    let logs_service = system
        .get_service::<ApplicationLogsService>()
        .map_err(|e| internal_error(e.to_string()))?
        .ok_or_else(|| {
            RpcError::method_not_found().with_data("ApplicationLogs service not available")
        })?;
    if logs_service.is_disabled() {
        return Err(internal_error(
            "ApplicationLogs service is disabled after an indexing error",
        ));
    }

    // 1. Single chain snapshot for tip height + TrimmedBlock headers & tx hashes
    // in `from..=to` (zero full Transaction body reads or re-hashing).
    let (current_index, block_meta) = {
        let store_cache = system.try_read_snapshot().map_err(internal_error)?;
        let ledger = LedgerContract::new();
        let tip = ledger.current_index(&store_cache).map_err(internal_error)?;
        if to > tip {
            return Err(RpcError::unknown_block());
        }
        let mut meta = Vec::with_capacity(span as usize);
        for height in from..=to {
            let block_hash = ledger
                .get_block_hash_by_index(&store_cache, height)
                .map_err(internal_error)?
                .ok_or_else(RpcError::unknown_block)?;
            let trimmed = ledger
                .get_trimmed_block(&store_cache, &block_hash)
                .map_err(internal_error)?
                .ok_or_else(RpcError::unknown_block)?;
            meta.push((
                height,
                block_hash,
                trimmed.header.timestamp(),
                trimmed.hashes,
            ));
        }
        (tip, meta)
    };

    let validated_root_index = system
        .state_store_typed()
        .ok()
        .flatten()
        .and_then(|state| state.root_indices().1);

    // 2. Single ApplicationLogs snapshot for every block and transaction in range.
    let log_keys: Vec<(UInt256, Vec<UInt256>)> = block_meta
        .iter()
        .map(|(_, hash, _, txs)| (*hash, txs.clone()))
        .collect();
    let raw_logs = logs_service
        .get_blocks_and_tx_logs_atomic(&log_keys)
        .map_err(internal_error)?;

    let mut total_tx_count = 0usize;
    let mut total_faulted_tx_count = 0u64;
    let mut blocks_json = Vec::with_capacity(block_meta.len());
    let mut standards = StandardVerifier::new(Some(system.as_ref()));

    for ((height, block_hash, block_time, _), (block_log_opt, tx_log_entries)) in
        block_meta.into_iter().zip(raw_logs)
    {
        let block_log = block_log_opt.ok_or_else(|| {
            internal_error(format!(
                "ApplicationLog missing for block {height} ({block_hash})"
            ))
        })?;
        let tx_count = tx_log_entries.len();
        total_tx_count = total_tx_count.saturating_add(tx_count);
        let mut faulted_tx_count = 0u64;
        let mut nep17_transfers = Vec::new();
        let mut nep11_transfers = Vec::new();

        extract_halt_transfers_from_log(
            &block_log,
            None,
            address_version,
            &filter,
            &mut standards,
            &mut nep17_transfers,
            &mut nep11_transfers,
            &mut faulted_tx_count,
        );
        for (tx_hash, tx_log_opt) in tx_log_entries {
            let tx_log = tx_log_opt.ok_or_else(|| {
                internal_error(format!(
                    "ApplicationLog missing for transaction {tx_hash} in block {height}"
                ))
            })?;
            extract_halt_transfers_from_log(
                &tx_log,
                Some(&tx_hash),
                address_version,
                &filter,
                &mut standards,
                &mut nep17_transfers,
                &mut nep11_transfers,
                &mut faulted_tx_count,
            );
        }
        total_faulted_tx_count = total_faulted_tx_count.saturating_add(faulted_tx_count);
        let confirmations = u64::from(current_index.saturating_sub(height)).saturating_add(1);
        let state_root_validated = validated_root_index.map(|validated| height <= validated);

        blocks_json.push(json!({
            "blockhash": block_hash.to_string(),
            "index": height,
            "time": block_time,
            "confirmations": confirmations,
            "state_root_validated": state_root_validated,
            "tx_count": tx_count,
            "faulted_tx_count": faulted_tx_count,
            "nep17_transfers": nep17_transfers,
            "nep11_transfers": nep11_transfers,
        }));
    }
    drop(standards);

    let asset_filter_json = filter.assets.as_ref().map(|set| {
        let mut sorted: Vec<String> = set.iter().map(ToString::to_string).collect();
        sorted.sort();
        Value::Array(sorted.into_iter().map(Value::String).collect())
    });

    Ok(json!({
        "from": from,
        "to": to,
        "current_height": current_index,
        "state_root_validated_index": validated_root_index,
        "address_version": address_version,
        "asset_filter": asset_filter_json,
        "address_filter": filter.address.map(|h| WalletHelper::to_address(&h, address_version)),
        "verified_only": filter.verified_only,
        "block_count": blocks_json.len(),
        "tx_count": total_tx_count,
        "faulted_tx_count": total_faulted_tx_count,
        "blocks": blocks_json,
    }))
}

fn percentile_sorted(sorted: &[i64], numerator: usize, denominator: usize) -> i64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * numerator) / denominator;
    sorted[idx]
}

/// Returns current on-chain `PolicyContract` fee parameters, `ValidUntilBlock`
/// recommendation, and live verified mempool fee-per-byte distribution in one
/// consistent snapshot for offline HSM/MPC withdrawal builders.
pub(crate) fn get_fee_info(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
    let system = server.system();
    let settings = system.settings();

    let (
        current_height,
        fee_per_byte,
        exec_fee_factor,
        storage_price,
        milliseconds_per_block,
        max_valid_until_block_increment,
    ) = {
        let store_cache = system.try_read_snapshot().map_err(internal_error)?;
        let ledger = LedgerContract::new();
        let height = ledger.current_index(&store_cache).map_err(internal_error)?;
        let policy = PolicyContract::new();
        let fee_per_byte = policy
            .get_fee_per_byte_snapshot(&store_cache)
            .map_err(internal_error)?;
        let exec_fee_factor = policy
            .get_exec_fee_factor_snapshot(&store_cache, settings, height)
            .map_err(internal_error)?;
        let faun = settings.is_hardfork_enabled(Hardfork::HfFaun, height);
        let storage_price = policy
            .get_fee_settings_snapshot(&store_cache, faun)
            .map_or(PolicyContract::DEFAULT_STORAGE_PRICE, |(_, sp)| sp);
        let ms_per_block =
            PolicyContract::rpc_milliseconds_per_block_cache(store_cache.data_cache(), settings)
                .unwrap_or(settings.milliseconds_per_block);
        let max_vub_inc = policy
            .get_max_valid_until_block_increment_snapshot(&store_cache, settings)
            .map_err(internal_error)?;
        (
            height,
            fee_per_byte,
            exec_fee_factor,
            storage_price,
            ms_per_block,
            max_vub_inc,
        )
    };

    let (verified_count, unverified_count, mut fee_samples) = {
        let mempool = system.mempool();
        let pool = mempool.lock();
        let verified = pool.verified_count();
        let unverified = pool.unverified_count();
        let txs = pool.get_sorted_verified_transactions(MAX_FEE_SAMPLE_TXS);
        let samples: Vec<i64> = txs.iter().map(|tx| tx.fee_per_byte()).collect();
        (verified, unverified, samples)
    };

    let mempool_fee_per_byte = if fee_samples.is_empty() {
        Value::Null
    } else {
        fee_samples.sort_unstable();
        json!({
            "sample_size": fee_samples.len(),
            "min": fee_samples[0],
            "p50": percentile_sorted(&fee_samples, 50, 100),
            "p90": percentile_sorted(&fee_samples, 90, 100),
            "max": fee_samples[fee_samples.len() - 1],
        })
    };

    let recommended_vub = current_height
        .saturating_add(DEFAULT_RECOMMENDED_VUB_DELTA.min(max_valid_until_block_increment.max(1)));

    Ok(json!({
        "current_height": current_height,
        "recommended_valid_until_block": recommended_vub,
        "max_valid_until_block_increment": max_valid_until_block_increment,
        "network_magic": settings.network,
        "address_version": settings.address_version,
        "milliseconds_per_block": milliseconds_per_block,
        "fee_per_byte": fee_per_byte,
        "exec_fee_factor": exec_fee_factor,
        "storage_price": storage_price,
        "mempool_verified_count": verified_count,
        "mempool_unverified_count": unverified_count,
        "mempool_tracked_local_txs": system.tracked_local_tx_count(),
        "mempool_fee_per_byte": mempool_fee_per_byte,
    }))
}

/// Returns point-in-time NEP-17 balances for up to [`MAX_BATCH_BALANCE_ADDRESSES`]
/// accounts from one consistent `TokensTracker` + chain snapshot pair for
/// exchange Proof-of-Reserves and hot-wallet sweep reconciliation.
pub(crate) fn get_batch_nep17_balances(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    let raw_list = params
        .first()
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_params("expected non-empty array of addresses"))?;
    if raw_list.is_empty() {
        return Err(invalid_params("addresses array must not be empty"));
    }
    if raw_list.len() > MAX_BATCH_BALANCE_ADDRESSES {
        return Err(invalid_params(format!(
            "addresses array length {} exceeds maximum of {MAX_BATCH_BALANCE_ADDRESSES}",
            raw_list.len()
        )));
    }

    let system = server.system();
    let address_version = system.settings().address_version;
    let mut parsed_hashes = Vec::with_capacity(raw_list.len());
    for entry in raw_list {
        let text = entry
            .as_str()
            .ok_or_else(|| invalid_params("every address entry must be a string"))?;
        let hash = address_hash(text.trim(), address_version)
            .map_err(|_| invalid_params(format!("invalid Neo N3 address '{text}'")))?;
        parsed_hashes.push(hash);
    }

    let snapshot =
        crate::rpc_server_tokens_tracker::nep17_balances_batch_snapshot(server, &parsed_hashes)?;

    let accounts: Vec<Value> = snapshot
        .accounts
        .into_iter()
        .map(|(script_hash, balance, unclaimed_gas)| {
            json!({
                "address": WalletHelper::to_address(&script_hash, address_version),
                "scripthash": script_hash.to_string(),
                "unclaimed_gas": unclaimed_gas,
                "balance": balance,
            })
        })
        .collect();

    Ok(json!({
        "blockindex": snapshot.block_index,
        "blockhash": snapshot.block_hash.map(|h| h.to_string()),
        "state_root_hash": snapshot.state_root_hash.map(|h| h.to_string()),
        "state_root_validated": snapshot.state_root_validated,
        "tracker_indexed_height": snapshot.tracker_indexed_height,
        "height_consistent": snapshot.height_consistent,
        "address_version": address_version,
        "accounts": accounts,
    }))
}

/// Returns unified lifecycle status for a transaction (`confirmed`,
/// `mempool_verified`, `mempool_unverified`, `recently_rejected`, or `not_found`)
/// including confirmations, `StateRoot` finality, `vmstate`/`exception`, and
/// mempool expiry countdown.
pub(crate) fn get_transaction_status(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    let tx_hash = expect_hex_hash_param(params, 0, "gettransactionstatus")?;
    let system = server.system();
    let tracked_for_rebroadcast = system.is_local_transaction_tracked(&tx_hash);

    // 1. Check persisted chain ledger in one snapshot.
    let store_cache = system.try_read_snapshot().map_err(internal_error)?;
    let ledger = LedgerContract::new();
    let current_height = ledger.current_index(&store_cache).map_err(internal_error)?;
    if let Some(tx_state) = ledger
        .get_transaction_state(&store_cache, &tx_hash)
        .map_err(internal_error)?
    {
        let block_index = tx_state.block_index();
        let block_hash = ledger
            .get_block_hash_by_index(&store_cache, block_index)
            .map_err(internal_error)?;
        let block_time = block_hash.and_then(|hash| {
            ledger
                .get_trimmed_block(&store_cache, &hash)
                .ok()
                .flatten()
                .map(|b| b.header.timestamp())
        });
        drop(store_cache);

        let confirmations = u64::from(current_height.saturating_sub(block_index)).saturating_add(1);
        let state_root_validated = system.state_store_typed().ok().flatten().map(|state| {
            let (_, validated) = state.root_indices();
            validated.is_some_and(|validated_idx| block_index <= validated_idx)
        });

        let (vmstate, exception) = system
            .get_service::<ApplicationLogsService>()
            .ok()
            .flatten()
            .and_then(|logs| logs.get_transaction_log(&tx_hash))
            .and_then(|log| {
                let exec = log.get("executions")?.as_array()?.first()?;
                let state = exec
                    .get("vmstate")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let exc = exec
                    .get("exception")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some((state, exc))
            })
            .unwrap_or((None, None));

        let tx = tx_state.transaction();
        let sender = tx.sender().map(|s| s.to_string());
        // Once confirmed on-chain, remove from the pending rebroadcast tracker
        // immediately so callers and gauges never observe stale pending status.
        if tracked_for_rebroadcast {
            system.untrack_local_transaction(&tx_hash);
        }
        return Ok(json!({
            "txid": tx_hash.to_string(),
            "status": "confirmed",
            "current_height": current_height,
            "blockhash": block_hash.map(|h| h.to_string()),
            "blockindex": block_index,
            "blocktime": block_time,
            "confirmations": confirmations,
            "state_root_validated": state_root_validated,
            "vmstate": vmstate,
            "exception": exception,
            "valid_until_block": tx.valid_until_block(),
            "network_fee": tx.network_fee().to_string(),
            "system_fee": tx.system_fee().to_string(),
            "sender": sender,
            "tracked_for_rebroadcast": false,
        }));
    }
    drop(store_cache);

    // 2. Check live mempool (verified vs unverified).
    let pool_entry = {
        let mempool = system.mempool();
        let pool = mempool.lock();
        pool.try_get_with_verified(&tx_hash)
    };
    if let Some((tx, is_verified)) = pool_entry {
        let vub = tx.valid_until_block();
        let blocks_until_expiry = vub.saturating_sub(current_height);
        return Ok(json!({
            "txid": tx_hash.to_string(),
            "status": if is_verified { "mempool_verified" } else { "mempool_unverified" },
            "current_height": current_height,
            "valid_until_block": vub,
            "blocks_until_expiry": blocks_until_expiry,
            "network_fee": tx.network_fee().to_string(),
            "system_fee": tx.system_fee().to_string(),
            "sender": tx.sender().map(|s| s.to_string()),
            "tracked_for_rebroadcast": tracked_for_rebroadcast,
        }));
    }

    // 3. Distinguish recently rejected from unknown.
    let status = if system.is_recently_rejected(&tx_hash) {
        "recently_rejected"
    } else {
        "not_found"
    };
    Ok(json!({
        "txid": tx_hash.to_string(),
        "status": status,
        "current_height": current_height,
        "tracked_for_rebroadcast": tracked_for_rebroadcast,
    }))
}

/// Validates a signed raw Neo N3 transaction against the node's anomaly firewall,
/// full consensus verification (`verify_transaction`), and optional read-only VM
/// `Application` dry-run **without** inserting into the mempool or broadcasting
/// to P2P peers (`testmempoolaccept` equivalent for offline HSM/MPC withdrawal
/// pipelines).
pub(crate) fn validate_raw_transaction(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    let text = params
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params("expected base64-encoded raw transaction string"))?;
    let simulate = match params.get(1) {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(invalid_params("'simulate' parameter must be a boolean")),
    };
    let raw = decode_read_base64(text).ok_or_else(|| {
        invalid_params("Invalid Transaction Format: Expected Base64-encoded string")
    })?;
    if raw.len() > MAX_TRANSACTION_SIZE {
        return Err(
            RpcError::invalid_size().with_data("Transaction size exceeds the maximum allowed.")
        );
    }
    let tx =
        Transaction::from_bytes(&raw).map_err(|_| invalid_params("Invalid Transaction Format"))?;
    let tx_hash = tx.hash();
    let system = server.system();
    let settings = system.settings();

    let firewall_match = system
        .tx_firewall()
        .check_transaction(&tx, neo_primitives::time_provider::unix_millis());

    let store_cache = system.try_read_snapshot().map_err(internal_error)?;
    let ledger = LedgerContract::new();
    let current_height = ledger.current_index(&store_cache).map_err(internal_error)?;
    let already_confirmed = ledger
        .contains_transaction(&store_cache, &tx_hash)
        .map_err(internal_error)?;
    let already_in_mempool = {
        let mempool = system.mempool();
        let pool = mempool.lock();
        pool.contains_key(&tx_hash)
    };

    let verify_result = if already_confirmed {
        VerifyResult::AlreadyExists
    } else if already_in_mempool {
        VerifyResult::AlreadyInPool
    } else {
        let verify_ctx = TransactionVerificationContext::new();
        verify_transaction(
            &tx,
            settings,
            store_cache.data_cache(),
            Some(&verify_ctx),
            &[],
        )
    };

    let simulation = if simulate && firewall_match.is_none() {
        let max_gas = server.settings().max_gas_invoke.max(0);
        let tx_arc: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx.clone());
        let persisting_block =
            crate::session::Session::dummy_persisting_block_for_snapshot(&store_cache, settings)?;
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            Some(tx_arc),
            store_cache.data_cache_arc(),
            Some(persisting_block),
            settings.clone(),
            max_gas,
            None,
            neo_execution::native::composition::default_native_services(),
        )
        .map_err(|err| internal_error(err.to_string()))?;
        engine
            .load_script(tx.script().to_vec(), CallFlags::ALL, None)
            .map_err(|err| internal_error(err.to_string()))?;
        engine.set_execution_deadline(Some(
            std::time::Instant::now() + crate::session::DEFAULT_RPC_VM_TIMEOUT,
        ));
        engine.execute_allow_fault();
        let halted = engine.state() == VmState::HALT;
        let vmstate = if halted { "HALT" } else { "FAULT" };
        let gas_consumed = engine.fee_consumed();
        let system_fee_sufficient = tx.system_fee() >= gas_consumed;
        let exception = engine
            .fault_exception()
            .map(crate::application_logs::csharp_fault_exception_message);
        Some((
            halted && system_fee_sufficient,
            json!({
                "vmstate": vmstate,
                "gasconsumed": gas_consumed.to_string(),
                "system_fee_sufficient": system_fee_sufficient,
                "exception": exception,
            }),
        ))
    } else {
        None
    };
    drop(store_cache);

    let sim_ok = simulation.as_ref().is_none_or(|(halted, _)| *halted);
    let valid = firewall_match.is_none() && verify_result == VerifyResult::Succeed && sim_ok;
    let valid_until_block = tx.valid_until_block();
    let blocks_until_expiry = valid_until_block.saturating_sub(current_height);

    Ok(json!({
        "valid": valid,
        "txid": tx_hash.to_string(),
        "sender": tx.sender().map(|s| s.to_string()),
        "current_height": current_height,
        "valid_until_block": valid_until_block,
        "blocks_until_expiry": blocks_until_expiry,
        "network_fee": tx.network_fee().to_string(),
        "system_fee": tx.system_fee().to_string(),
        "size_bytes": raw.len(),
        "verify_result": format!("{verify_result:?}"),
        "already_confirmed": already_confirmed,
        "already_in_mempool": already_in_mempool,
        "firewall_blocked": firewall_match.is_some(),
        "firewall_reason": firewall_match.map(|m| format!("{}: {}", m.target_display, m.reason)),
        "simulation": simulation.map(|(_, v)| v),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_logs::ApplicationLogsSettings;
    use neo_cryptography::Base64;
    use neo_protocol::ProtocolSettings;
    use neo_storage::persistence::providers::MemoryStore;
    use neo_system::NeoSystem;
    use std::sync::Arc;

    #[test]
    fn extract_halt_transfers_filters_fault_and_decodes_nep17_and_nep11() {
        let from = UInt160::from_bytes(&[0x11; 20]).unwrap();
        let to = UInt160::from_bytes(&[0x22; 20]).unwrap();
        let asset17 = "0xd2a4cff31913016155e38e474a2c06d08be276cf";
        let asset11 = "0x3333333333333333333333333333333333333333";
        let tx_halt = UInt256::from([0xAA; 32]);
        let tx_fault = UInt256::from([0xBB; 32]);

        let halt_log = json!({
            "txid": tx_halt.to_string(),
            "executions": [{
                "trigger": "Application",
                "vmstate": "HALT",
                "notifications": [
                    {
                        "contract": asset17,
                        "eventname": "Transfer",
                        "state": {
                            "type": "Array",
                            "value": [
                                { "type": "ByteString", "value": Base64::encode(from.as_byte_slice()) },
                                { "type": "ByteString", "value": Base64::encode(to.as_byte_slice()) },
                                { "type": "Integer", "value": "150000000" }
                            ]
                        }
                    },
                    {
                        "contract": asset11,
                        "eventname": "Transfer",
                        "state": {
                            "type": "Array",
                            "value": [
                                { "type": "Any" },
                                { "type": "ByteString", "value": Base64::encode(to.as_byte_slice()) },
                                { "type": "Integer", "value": "1" },
                                { "type": "ByteString", "value": Base64::encode(b"nft-42") }
                            ]
                        }
                    }
                ]
            }]
        });
        let fault_log = json!({
            "txid": tx_fault.to_string(),
            "executions": [{
                "trigger": "Application",
                "vmstate": "FAULT",
                "notifications": [
                    {
                        "contract": asset17,
                        "eventname": "Transfer",
                        "state": {
                            "type": "Array",
                            "value": [
                                { "type": "ByteString", "value": Base64::encode(from.as_byte_slice()) },
                                { "type": "ByteString", "value": Base64::encode(to.as_byte_slice()) },
                                { "type": "Integer", "value": "999999999" }
                            ]
                        }
                    }
                ]
            }]
        });

        let mut nep17 = Vec::new();
        let mut nep11 = Vec::new();
        let mut faulted = 0u64;
        let default_filter = TransferFilter::default();
        let mut standards = StandardVerifier::new(None);
        extract_halt_transfers_from_log(
            &halt_log,
            Some(&tx_halt),
            53,
            &default_filter,
            &mut standards,
            &mut nep17,
            &mut nep11,
            &mut faulted,
        );
        extract_halt_transfers_from_log(
            &fault_log,
            Some(&tx_fault),
            53,
            &default_filter,
            &mut standards,
            &mut nep17,
            &mut nep11,
            &mut faulted,
        );

        assert_eq!(faulted, 1, "FAULT tx must be counted and never credited");
        assert_eq!(nep17.len(), 1);
        assert_eq!(nep17[0]["txid"], tx_halt.to_string());
        assert_eq!(nep17[0]["notification_index"], 0);
        assert_eq!(nep17[0]["amount"], "150000000");
        assert_eq!(
            nep17[0]["asset_standard_verified"], true,
            "native GAS must be marked standard-verified"
        );
        assert_eq!(
            nep17[0]["from_address"],
            WalletHelper::to_address(&from, 53)
        );
        assert_eq!(nep17[0]["to_address"], WalletHelper::to_address(&to, 53));

        assert_eq!(nep11.len(), 1);
        assert_eq!(nep11[0]["asset_standard_verified"], false);
        assert!(nep11[0]["from_hash"].is_null());
        assert!(nep11[0]["from_address"].is_null());
        assert_eq!(
            nep11[0]["token_id_hex"],
            format!("0x{}", Hex::encode(b"nft-42"))
        );

        // DEPOSafe: negative Transfer amounts must be dropped outright.
        let neg_log = json!({
            "txid": tx_halt.to_string(),
            "executions": [{
                "trigger": "Application",
                "vmstate": "HALT",
                "notifications": [{
                    "contract": asset17,
                    "eventname": "Transfer",
                    "state": {
                        "type": "Array",
                        "value": [
                            { "type": "ByteString", "value": Base64::encode(from.as_byte_slice()) },
                            { "type": "ByteString", "value": Base64::encode(to.as_byte_slice()) },
                            { "type": "Integer", "value": "-100" }
                        ]
                    }
                }]
            }]
        });
        let mut neg17 = Vec::new();
        let mut neg11 = Vec::new();
        extract_halt_transfers_from_log(
            &neg_log,
            Some(&tx_halt),
            53,
            &default_filter,
            &mut standards,
            &mut neg17,
            &mut neg11,
            &mut faulted,
        );
        assert!(
            neg17.is_empty(),
            "negative Transfer amounts must be rejected"
        );

        // Multi-asset whitelist + verified_only drops unverified contracts cleanly.
        let mut filtered17 = Vec::new();
        let mut filtered11 = Vec::new();
        let filter = TransferFilter::parse(
            Some(&json!({
                "asset": format!("{asset17},{asset11}"),
                "address": WalletHelper::to_address(&to, 53),
                "verified_only": true,
            })),
            53,
        )
        .expect("multi-asset filter");
        extract_halt_transfers_from_log(
            &halt_log,
            Some(&tx_halt),
            53,
            &filter,
            &mut standards,
            &mut filtered17,
            &mut filtered11,
            &mut faulted,
        );
        assert_eq!(filtered17.len(), 1);
        assert!(
            filtered11.is_empty(),
            "verified_only must filter out non-standard contracts"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_raw_transaction_checks_tx_without_mutating_mempool() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).expect("system");
        let server = RpcServer::new(system.clone(), Default::default());

        let mut tx = Transaction::new();
        tx.set_valid_until_block(100);
        tx.set_signers(vec![neo_protocol::payloads::signer::Signer::new(
            UInt160::from([0x11; 20]),
            neo_primitives::WitnessScope::CALLED_BY_ENTRY,
        )]);
        tx.set_witnesses(vec![neo_protocol::payloads::witness::Witness::new()]);
        tx.set_script(vec![neo_vm::OpCode::PUSH1 as u8]);
        let bytes = tx.to_bytes();
        let b64 = Base64::encode(&bytes);

        let res = validate_raw_transaction(&server, &[Value::String(b64), Value::Bool(true)])
            .expect("validate dry-run");
        assert_eq!(res["txid"], tx.hash().to_string());
        assert_eq!(res["firewall_blocked"], false);
        assert_eq!(res["already_confirmed"], false);
        assert_eq!(res["already_in_mempool"], false);
        // Unsigned tx fails consensus witness/signer verification, yet VM simulation runs cleanly.
        assert_eq!(res["valid"], false);
        assert_eq!(res["simulation"]["vmstate"], "HALT");
        // Strictly read-only: must never touch mempool or local tracker.
        assert_eq!(system.mempool().lock().count(), 0);
        assert_eq!(system.tracked_local_tx_count(), 0);

        let bad_err = validate_raw_transaction(&server, &[Value::String("not-valid-b64!".into())])
            .expect_err("malformed base64 must return invalid params");
        assert_eq!(bad_err.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fee_info_and_range_and_batch_bounds_are_enforced() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).expect("system");
        let server = RpcServer::new(system, Default::default());

        let fees = get_fee_info(&server, &[]).expect("fee info");
        assert_eq!(fees["current_height"], 0);
        assert!(fees["fee_per_byte"].as_i64().unwrap() > 0);
        assert!(fees["exec_fee_factor"].as_u64().unwrap() > 0);
        assert!(fees["recommended_valid_until_block"].as_u64().unwrap() > 0);
        assert!(fees["mempool_fee_per_byte"].is_null());

        let range_err =
            get_block_transfers_range(&server, &[json!(0), json!(MAX_TRANSFER_RANGE_BLOCKS)])
                .expect_err("range exceeding MAX_TRANSFER_RANGE_BLOCKS must fail");
        assert_eq!(range_err.code(), RpcError::invalid_params().code());

        let inverted_err = get_block_transfers_range(&server, &[json!(10), json!(5)])
            .expect_err("inverted range must fail");
        assert_eq!(inverted_err.code(), RpcError::invalid_params().code());

        let empty_batch =
            get_batch_nep17_balances(&server, &[json!([])]).expect_err("empty batch must fail");
        assert_eq!(empty_batch.code(), RpcError::invalid_params().code());

        let oversized: Vec<Value> = (0..=MAX_BATCH_BALANCE_ADDRESSES)
            .map(|_| json!("0x1111111111111111111111111111111111111111"))
            .collect();
        let oversized_err = get_batch_nep17_balances(&server, &[Value::Array(oversized)])
            .expect_err("oversized batch must fail");
        assert_eq!(oversized_err.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transaction_status_reports_not_found_and_tracked_state() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).expect("system");
        let server = RpcServer::new(system.clone(), Default::default());

        let tx_hash = UInt256::from([0x77; 32]);
        let res =
            get_transaction_status(&server, &[Value::String(tx_hash.to_string())]).expect("status");
        assert_eq!(res["status"], "not_found");
        assert_eq!(res["tracked_for_rebroadcast"], false);

        system.track_local_transaction(tx_hash, 999);
        let res =
            get_transaction_status(&server, &[Value::String(tx_hash.to_string())]).expect("status");
        assert_eq!(res["status"], "not_found");
        assert_eq!(res["tracked_for_rebroadcast"], true);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn block_application_logs_and_transfers_fail_closed_when_logs_missing() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings.clone(), None, None).expect("system");
        let logs_store: Arc<dyn neo_storage::persistence::Store> = Arc::new(MemoryStore::new());
        let app_logs = Arc::new(ApplicationLogsService::new(
            ApplicationLogsSettings {
                network: settings.network,
                ..ApplicationLogsSettings::default()
            },
            logs_store,
        ));
        system
            .add_service::<ApplicationLogsService, _>(app_logs)
            .expect("register logs");
        let server = RpcServer::new(system, Default::default());

        let err = get_block_transfers(&server, &[json!(0)])
            .expect_err("missing block application log must fail closed");
        assert_eq!(err.code(), RpcError::internal_server_error().code());
    }
}
