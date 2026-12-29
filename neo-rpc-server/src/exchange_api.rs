//! Exchange-oriented atomic read endpoints for deposit scanning and withdrawal lifecycle tracking.
//!
//! Exposed via REST v1 (`/api/v1/blocks/{id}/applicationlogs`,
//! `/api/v1/blocks/{id}/transfers`, `/api/v1/transactions/{hash}/receipt`,
//! and `/api/v1/transactions/{hash}/status`) and
//! opt-in `experimental_*` JSON-RPC methods without modifying any standard
//! Neo N3 C# `v3.11.6` RPC semantics.

use crate::application_logs::ApplicationLogsService;
use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    address_hash, decode_read_base64, expect_hex_hash_param, internal_error, invalid_params,
    state_root_at_height,
};
use crate::rpc_server::RpcServer;
use crate::rpc_server_node::{WITNESS_TIMEOUT_REASON, witness_retry_after_ms};
use neo_cryptography::{Hex, MerkleTree};
use neo_execution::application_engine::{ApplicationEngine, FEE_FACTOR};
use neo_execution::ledger::validation::transaction_workers::{TrialFailure, run_transaction_trial};
use neo_execution::native::ledger_contract::{HashOrIndex, LedgerContract};
use neo_execution::native::trimmed_block::TrimmedBlock;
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

pub(crate) mod preflight;
mod receipt;
pub(crate) use receipt::get_transaction_receipt;
use receipt::{ConfirmedStatus, read_confirmations, resolve_confirmation};
pub use receipt::{TransactionReceipt, read_transaction_receipt};

#[cfg(any(feature = "admin", feature = "mcp"))]
pub(crate) const TRANSACTION_STATUS_METHOD: &str = "experimental_gettransactionstatus";

const MAX_BIGINT_BYTES: usize = 32;
/// Maximum inclusive block span permitted in one `/api/v1/blocks/transfers` range query.
pub(crate) const MAX_TRANSFER_RANGE_BLOCKS: u32 = 64;
/// Maximum addresses permitted in one `/api/v1/reconcile/balances` batch query.
pub(crate) const MAX_BATCH_BALANCE_ADDRESSES: usize = 200;
/// Maximum listed-asset script hashes accepted in one transfer whitelist filter.
pub(crate) const MAX_ASSET_FILTER_ENTRIES: usize = 64;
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

/// Bind a retained block to its canonical index and transaction list. A
/// compact ledger can retain the previous hash without the corresponding body.
pub fn checked_block(
    ledger: &LedgerContract,
    store: &StoreCache,
    hash: UInt256,
    index: Option<u32>,
    tip: u32,
) -> Result<Option<TrimmedBlock>, RpcError> {
    let block = ledger
        .get_trimmed_block(store, &hash)
        .map_err(internal_error)?;
    // An indexed tip and the current-block pointer are independent ledger
    // entries. Check both pointers even if the block body was pruned.
    let known_height = index.or_else(|| block.as_ref().map(TrimmedBlock::index));
    if known_height == Some(tip) && ledger.current_hash(store).map_err(internal_error)? != hash {
        return Err(internal_error("inconsistent ledger tip hash"));
    }
    let Some(block) = block else {
        return Ok(None);
    };
    let height = block.index();
    let canonical = match index {
        // The caller already resolved this height to the requested hash.
        Some(expected) => expected == height,
        None => {
            ledger
                .get_block_hash_by_index(store, height)
                .map_err(internal_error)?
                == Some(hash)
        }
    };
    if !canonical || height > tip || block.try_hash().map_err(internal_error)? != hash {
        return Err(internal_error("inconsistent ledger block header"));
    }
    let ids = block.hashes();
    if MerkleTree::compute_root(ids).unwrap_or_default() != *block.header.merkle_root()
        || (ids.len() > 1 && ids.iter().collect::<HashSet<_>>().len() != ids.len())
    {
        return Err(internal_error("inconsistent ledger transaction list"));
    }
    Ok(Some(block))
}

struct AtomicBlockLogsBundle {
    store: StoreCache,
    block_hash: UInt256,
    previous_hash: UInt256,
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
    let store_cache = system.try_read_snapshot().map_err(internal_error)?;
    let (block_hash, previous_hash, block_index, block_time, current_index, tx_hashes) = {
        let ledger = LedgerContract::new();
        let (resolved_hash, index) = match target {
            HashOrIndex::Hash(hash) => (hash, None),
            HashOrIndex::Index(idx) => (
                ledger
                    .get_block_hash_by_index(&store_cache, idx)
                    .map_err(internal_error)?
                    .ok_or_else(RpcError::unknown_block)?,
                Some(idx),
            ),
        };
        let current_index = ledger.current_index(&store_cache).map_err(internal_error)?;
        let trimmed = checked_block(&ledger, &store_cache, resolved_hash, index, current_index)?
            .ok_or_else(RpcError::unknown_block)?;
        (
            resolved_hash,
            *trimmed.header.prev_hash(),
            trimmed.header.index(),
            trimmed.header.timestamp(),
            current_index,
            trimmed.hashes,
        )
    };
    let confirmations = u64::from(current_index.saturating_sub(block_index)).saturating_add(1);
    let state_root_validated =
        state_root_at_height(&store_cache, block_index)?.map(|root| root.witness.is_some());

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
        store: store_cache,
        block_hash,
        previous_hash,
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
        "previousblockhash": bundle.previous_hash.to_string(),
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
        if obj.contains_key("asset") && obj.contains_key("assets") {
            return Err(invalid_params("specify either 'asset' or 'assets'"));
        }
        let raw_assets = obj.get("asset").or_else(|| obj.get("assets"));
        let assets = match raw_assets.filter(|v| !v.is_null()) {
            None => None,
            Some(Value::String(s)) => {
                let mut set = HashSet::new();
                for (index, part) in s.split(',').enumerate() {
                    let trimmed = part.trim();
                    if index >= MAX_ASSET_FILTER_ENTRIES {
                        return Err(invalid_params(format!(
                            "asset filter exceeds maximum of {MAX_ASSET_FILTER_ENTRIES} entries"
                        )));
                    }
                    set.insert(
                        UInt160::parse(trimmed)
                            .map_err(|_| invalid_params("invalid asset script hash filter"))?,
                    );
                }
                Some(set)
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
                    set.insert(
                        UInt160::parse(trimmed)
                            .map_err(|_| invalid_params("invalid asset script hash filter"))?,
                    );
                }
                Some(set)
            }
            Some(_) => {
                return Err(invalid_params(
                    "asset filter must be a UInt160 hex string (comma-separated) or array",
                ));
            }
        };
        let address = match obj.get("address").filter(|v| !v.is_null()) {
            None => None,
            Some(Value::String(s)) => Some(
                address_hash(s.trim(), address_version)
                    .map_err(|_| invalid_params("invalid address filter"))?,
            ),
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
                "false" | "0" => false,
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

    fn matches_asset(&self, asset: UInt160) -> bool {
        self.assets.as_ref().is_none_or(|set| set.contains(&asset))
    }

    fn matches_address(&self, from: Option<UInt160>, to: Option<UInt160>) -> bool {
        self.address
            .is_none_or(|addr| from == Some(addr) || to == Some(addr))
    }
}

/// Resolve each manifest once in the same chain view as the block headers.
struct StandardVerifier<'a> {
    store: &'a StoreCache,
    cache: HashMap<UInt160, (bool, bool)>,
}

impl<'a> StandardVerifier<'a> {
    fn new(store: &'a StoreCache) -> Self {
        Self {
            store,
            cache: HashMap::new(),
        }
    }

    fn supports(&mut self, contract: UInt160, is_nep11: bool) -> Result<bool, RpcError> {
        if contract == NeoToken::contract_hash() || contract == GasToken::contract_hash() {
            return Ok(!is_nep11);
        }
        let result = match self.cache.entry(contract) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let state =
                    ContractManagement::get_contract_from_store_cache(self.store, &contract)
                        .map_err(internal_error)?;
                let supported = state.map_or((false, false), |state| {
                    let standards = &state.manifest.supported_standards;
                    (
                        standards.iter().any(|s| s.eq_ignore_ascii_case("NEP-17")),
                        standards.iter().any(|s| s.eq_ignore_ascii_case("NEP-11")),
                    )
                });
                *entry.insert(supported)
            }
        };
        Ok(if is_nep11 { result.1 } else { result.0 })
    }
}

fn is_application_execution(execution: &Value) -> bool {
    // Older transaction records omitted the trigger. An explicit trigger
    // must identify the application, never block or verification activity.
    execution.is_object() && execution.get("trigger").is_none_or(|t| t == "Application")
}

pub(crate) fn transaction_execution(log: &Value) -> Option<&Value> {
    let [execution] = log.get("executions")?.as_array()?.as_slice() else {
        return None;
    };
    is_application_execution(execution).then_some(execution)
}

// The ledger and ApplicationLogs commit separately. A log with the right hash
// can still contradict the chain's execution result. Fail the whole scan in
// either direction, even if this asset or address would have been filtered out.
fn check_transfer_execution(
    store: &StoreCache,
    hash: &UInt256,
    height: u32,
    huyao: bool,
    log: &Value,
) -> Result<(), RpcError> {
    let state = LedgerContract::new()
        .confirmed_transaction_vm_state(store.data_cache(), hash, height)
        .map_err(internal_error)?;
    let expected = match state {
        // Compact imports retain the inclusion height but not the body.
        None => return Ok(()),
        Some(VmState::NONE) if !huyao => return Ok(()),
        Some(state) => state.final_name().ok_or_else(|| {
            internal_error("ledger transaction has no valid final execution state")
        })?,
    };
    let matches = log
        .get("executions")
        .and_then(Value::as_array)
        .is_some_and(|executions| {
            !executions.is_empty()
                && executions.iter().all(|entry| {
                    entry["vmstate"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(expected))
                })
        });
    if !matches {
        return Err(internal_error(
            "transaction log disagrees with ledger VM state",
        ));
    }
    Ok(())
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
) -> Result<(), RpcError> {
    let executions = log
        .get("executions")
        .and_then(Value::as_array)
        .ok_or_else(|| internal_error("ApplicationLog missing executions"))?;
    if txid.is_some() && transaction_execution(log).is_none() {
        // Legacy repeated failures still count once. Never emit a prefix of
        // transfers from a contradictory or duplicated success record.
        if executions.len() > 1
            && executions.iter().all(|entry| {
                is_application_execution(entry)
                    && entry["vmstate"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case("FAULT"))
            })
        {
            *faulted_tx_count = faulted_tx_count.saturating_add(1);
            return Ok(());
        }
        return Err(internal_error(
            "transaction ApplicationLog needs one application execution",
        ));
    }
    let txid_value = txid.map_or(Value::Null, |h| Value::String(h.to_string()));

    for (exec_idx, execution) in executions.iter().enumerate() {
        let vmstate = execution
            .get("vmstate")
            .and_then(Value::as_str)
            .ok_or_else(|| internal_error("ApplicationLog execution missing VM state"))?;
        let trigger = execution.get("trigger").and_then(Value::as_str);
        let legacy_halt =
            txid.is_none() && ApplicationLogsService::legacy_native_halt(trigger, Some(vmstate));
        if !vmstate.eq_ignore_ascii_case("HALT") && !legacy_halt {
            if !vmstate.eq_ignore_ascii_case("FAULT") {
                return Err(internal_error(
                    "ApplicationLog execution has no final VM state",
                ));
            }
            if txid.is_some() {
                *faulted_tx_count = faulted_tx_count.saturating_add(1);
            }
            continue;
        }
        if ApplicationLogsService::notifications_truncated(execution) {
            return Err(internal_error(
                "HALT notification coverage uncertain: recover complete ApplicationLogs before advancing the scan",
            ));
        }
        let trigger = trigger.unwrap_or("Application");
        let notifications = execution
            .get("notifications")
            .and_then(Value::as_array)
            .ok_or_else(|| internal_error("HALT execution missing notifications array"))?;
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
            if !filter.matches_asset(asset_hash) {
                continue;
            }
            let Some(state) = notif.get("state") else {
                continue;
            };
            if !matches!(
                state.get("type").and_then(Value::as_str),
                Some("Array" | "Struct")
            ) {
                continue;
            }
            let Some(items) = state.get("value").and_then(Value::as_array) else {
                continue;
            };
            if items.len() != 3 && items.len() != 4 {
                continue;
            }
            // A rendering failure is an "error: ..." string in place of
            // a typed VM item. Silently skipping it can leak a partial total.
            let is_nep11 = items.len() == 4;
            if items
                .iter()
                .any(|item| item.as_str().is_some_and(|s| s.starts_with("error: ")))
            {
                if filter.verified_only && !standards.supports(asset_hash, is_nep11)? {
                    continue;
                }
                return Err(internal_error(
                    "ApplicationLog Transfer argument unavailable",
                ));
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
            if !filter.matches_address(from_opt, to_opt) {
                continue;
            }
            let asset_standard_verified = standards.supports(asset_hash, is_nep11)?;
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
    Ok(())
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
    let mut standards = StandardVerifier::new(&bundle.store);

    extract_halt_transfers_from_log(
        &bundle.block_log,
        None,
        bundle.address_version,
        &filter,
        &mut standards,
        &mut nep17_transfers,
        &mut nep11_transfers,
        &mut faulted_tx_count,
    )?;
    let huyao = server
        .system()
        .settings()
        .is_hardfork_enabled(Hardfork::HfHuyao, bundle.block_index);
    for (tx_hash, tx_log) in &bundle.tx_logs {
        check_transfer_execution(&bundle.store, tx_hash, bundle.block_index, huyao, tx_log)?;
        extract_halt_transfers_from_log(
            tx_log,
            Some(tx_hash),
            bundle.address_version,
            &filter,
            &mut standards,
            &mut nep17_transfers,
            &mut nep11_transfers,
            &mut faulted_tx_count,
        )?;
    }

    Ok(json!({
        "blockhash": bundle.block_hash.to_string(),
        "previousblockhash": bundle.previous_hash.to_string(),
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
    // in `from..=to`. Transaction states are checked against this snapshot
    // below without decoding transaction bodies or recomputing their hashes.
    let store_cache = system.try_read_snapshot().map_err(internal_error)?;
    let (current_index, tip_hash, block_meta) = {
        let ledger = LedgerContract::new();
        let tip = ledger.current_index(&store_cache).map_err(internal_error)?;
        if to > tip {
            return Err(RpcError::unknown_block());
        }
        let mut meta = Vec::with_capacity(span as usize);
        // The caller may only have the previous page's checkpoint. Include
        // the first link even when earlier block bodies have been pruned.
        let mut previous = (from == 0).then(UInt256::zero);
        for height in from..=to {
            let block_hash = ledger
                .get_block_hash_by_index(&store_cache, height)
                .map_err(internal_error)?
                .ok_or_else(RpcError::unknown_block)?;
            let trimmed = checked_block(&ledger, &store_cache, block_hash, Some(height), tip)?
                .ok_or_else(RpcError::unknown_block)?;
            let parent = *trimmed.header.prev_hash();
            if previous.is_some_and(|hash| hash != parent) {
                return Err(internal_error("inconsistent ledger block range"));
            }
            previous = Some(block_hash);
            meta.push((
                height,
                block_hash,
                parent,
                trimmed.header.timestamp(),
                trimmed.hashes,
            ));
        }
        let tip_hash = ledger.current_hash(&store_cache).map_err(internal_error)?;
        (tip, tip_hash, meta)
    };

    let validated_root_index = neo_system::state_service::read_validated_root_cursor(&store_cache)
        .map_err(internal_error)?;

    // 2. Single ApplicationLogs snapshot for every block and transaction in range.
    let log_keys: Vec<(UInt256, Vec<UInt256>)> = block_meta
        .iter()
        .map(|(_, hash, _, _, txs)| (*hash, txs.clone()))
        .collect();
    let raw_logs = logs_service
        .get_blocks_and_tx_logs_atomic(&log_keys)
        .map_err(internal_error)?;

    let mut total_tx_count = 0usize;
    let mut total_faulted_tx_count = 0u64;
    let mut blocks_json = Vec::with_capacity(block_meta.len());
    let mut standards = StandardVerifier::new(&store_cache);

    for ((height, block_hash, previous_hash, block_time, _), (block_log_opt, tx_log_entries)) in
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
        )?;
        let huyao = system
            .settings()
            .is_hardfork_enabled(Hardfork::HfHuyao, height);
        for (tx_hash, tx_log_opt) in tx_log_entries {
            let tx_log = tx_log_opt.ok_or_else(|| {
                internal_error(format!(
                    "ApplicationLog missing for transaction {tx_hash} in block {height}"
                ))
            })?;
            check_transfer_execution(&store_cache, &tx_hash, height, huyao, &tx_log)?;
            extract_halt_transfers_from_log(
                &tx_log,
                Some(&tx_hash),
                address_version,
                &filter,
                &mut standards,
                &mut nep17_transfers,
                &mut nep11_transfers,
                &mut faulted_tx_count,
            )?;
        }
        total_faulted_tx_count = total_faulted_tx_count.saturating_add(faulted_tx_count);
        let confirmations = u64::from(current_index.saturating_sub(height)).saturating_add(1);
        let state_root_validated =
            state_root_at_height(&store_cache, height)?.map(|root| root.witness.is_some());

        blocks_json.push(json!({
            "blockhash": block_hash.to_string(),
            "previousblockhash": previous_hash.to_string(),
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

    let asset_filter_json = filter.assets.as_ref().map(|set| {
        let mut sorted: Vec<String> = set.iter().map(ToString::to_string).collect();
        sorted.sort();
        Value::Array(sorted.into_iter().map(Value::String).collect())
    });

    Ok(json!({
        "from": from,
        "to": to,
        "current_height": current_index,
        "tip_hash": tip_hash.to_string(),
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
/// recommendation from one ledger snapshot, and a live sample of verified
/// mempool fees for offline HSM/MPC withdrawal builders.
pub(crate) fn get_fee_info(server: &RpcServer, _params: &[Value]) -> Result<Value, RpcError> {
    let system = server.system();
    let settings = system.settings();

    let (
        current_height,
        fee_per_byte,
        exec_fee_factor_with_decimals,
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
        if fee_per_byte < 0 {
            return Err(internal_error("invalid Policy fee per byte"));
        }
        let faun = settings.is_hardfork_enabled(Hardfork::HfFaun, height);
        let (exec_fee_factor_with_decimals, storage_price) = policy
            .get_fee_settings_snapshot(&store_cache, faun)
            .ok_or_else(|| {
                internal_error("invalid Policy execution fee factor or storage price")
            })?;
        let ms_per_block =
            PolicyContract::rpc_milliseconds_per_block_cache(store_cache.data_cache(), settings)
                .filter(|ms| *ms > 0)
                .ok_or_else(|| internal_error("invalid Policy block interval"))?;
        let max_vub_inc = policy
            .get_max_valid_until_block_increment_snapshot(&store_cache, settings)
            .map_err(internal_error)?;
        if max_vub_inc == 0 || height == u32::MAX {
            return Err(internal_error(
                "no valid transaction expiry height is available",
            ));
        }
        (
            height,
            fee_per_byte,
            exec_fee_factor_with_decimals,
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
        .saturating_add(DEFAULT_RECOMMENDED_VUB_DELTA.min(max_valid_until_block_increment));
    let exec_fee_factor =
        u32::try_from(exec_fee_factor_with_decimals / FEE_FACTOR).map_err(internal_error)?;

    Ok(json!({
        "current_height": current_height,
        "recommended_valid_until_block": recommended_vub,
        "max_valid_until_block_increment": max_valid_until_block_increment,
        "network_magic": settings.network,
        "address_version": settings.address_version,
        "milliseconds_per_block": milliseconds_per_block,
        "fee_per_byte": fee_per_byte,
        "exec_fee_factor": exec_fee_factor,
        "exec_fee_factor_with_decimals": exec_fee_factor_with_decimals,
        "exec_fee_factor_scale": FEE_FACTOR,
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
        let hash = address_hash(text.trim(), address_version).map_err(|_| {
            invalid_params(format!(
                "invalid Neo N3 address '{}'",
                crate::rpc_helpers::preview_text(text)
            ))
        })?;
        parsed_hashes.push(hash);
    }

    let snapshot =
        crate::rpc_server_tokens_tracker::nep17_balances_batch_snapshot(server, &parsed_hashes)?;

    let accounts: Vec<Value> = snapshot
        .accounts
        .into_iter()
        .map(|account| {
            json!({
                "address": WalletHelper::to_address(&account.script_hash, address_version),
                "scripthash": account.script_hash.to_string(),
                "unclaimed_gas": account.unclaimed_gas,
                "balance": account.balances,
                "balances_complete": account.balances_complete,
                "metadata_timed_out": account.metadata_timed_out,
            })
        })
        .collect();

    Ok(json!({
        "blockindex": snapshot.block_index,
        "blockhash": snapshot.block_hash.map(|h| h.to_string()),
        "state_root_hash": snapshot.state_root_hash.map(|h| h.to_string()),
        "state_root_validated": snapshot.state_root_validated,
        "tracker_indexed_height": snapshot.tracker_indexed_height,
        "tracker_binding_verified": snapshot.tracker_binding_verified,
        "height_consistent": snapshot.height_consistent,
        "nep17_balance_gap": snapshot.nep17_balance_gap,
        "ncsp_balance_seed": snapshot.ncsp_balance_seed.map(|seed| json!({
            "cutoff_height": seed.cutoff_height,
            "cutoff_hash": seed.cutoff_hash.to_string(),
            "holder_hints": seed.holder_hints,
            "nep17_verified_rows": seed.nep17_verified_rows,
        })),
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
    transaction_status(server.system_ref(), tx_hash, StatusView::Rpc)
}

pub(crate) enum StatusView {
    /// The exchange RPC also retires confirmed and expired local registrations.
    Rpc,
    /// Include local operator policy without changing the pool or tracking table.
    #[cfg(any(feature = "admin", feature = "mcp"))]
    Inspect,
}

pub(crate) fn transaction_status(
    system: &neo_system::NeoSystem,
    tx_hash: UInt256,
    view: StatusView,
) -> Result<Value, RpcError> {
    // 1. Check persisted chain ledger in one snapshot.
    let store_cache = system.try_read_snapshot().map_err(internal_error)?;
    let ledger = LedgerContract::new();
    let current_height = ledger.current_index(&store_cache).map_err(internal_error)?;
    let confirmed = read_confirmations(
        &ledger,
        &store_cache,
        &[tx_hash],
        current_height,
        system.settings().network,
    )?
    .pop()
    .flatten();
    drop(store_cache);
    resolve_status(system, tx_hash, current_height, confirmed, view)
}

/// Pin the ledger once for all requested hashes. Release it before consulting
/// independently persisted application logs or taking any live pool locks.
#[cfg(any(feature = "admin", feature = "mcp"))]
pub(crate) fn inspect_transaction_statuses(
    system: &neo_system::NeoSystem,
    hashes: &[UInt256],
) -> Result<(u32, UInt256, Vec<Value>), RpcError> {
    let store = system.try_read_snapshot().map_err(internal_error)?;
    let ledger = LedgerContract::new();
    let height = ledger.current_index(&store).map_err(internal_error)?;
    let tip = ledger.current_hash(&store).map_err(internal_error)?;
    let records = read_confirmations(&ledger, &store, hashes, height, system.settings().network)?;
    drop(store);
    let statuses = hashes
        .iter()
        .zip(records)
        .map(|(&hash, record)| resolve_status(system, hash, height, record, StatusView::Inspect))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((height, tip, statuses))
}

fn resolve_status(
    system: &neo_system::NeoSystem,
    tx_hash: UInt256,
    current_height: u32,
    confirmed: Option<ConfirmedStatus>,
    view: StatusView,
) -> Result<Value, RpcError> {
    if let Some(record) = confirmed {
        let receipt = resolve_confirmation(system, tx_hash, current_height, record)?;
        // Do not retire a withdrawal when the read failed. Operator inspection
        // must never mutate the tracking table, even after a successful read.
        if matches!(view, StatusView::Rpc) {
            system.untrack_local_transaction(&tx_hash);
        }
        let tx = receipt.transaction.as_ref();
        let sender = tx.and_then(Transaction::sender).map(|s| s.to_string());
        let mut row = receipt.summary(tx_hash, current_height);
        row["exception"] = json!(receipt.exception);
        row["valid_until_block"] = json!(tx.map(Transaction::valid_until_block));
        row["network_fee"] = json!(tx.map(|tx| tx.network_fee().to_string()));
        row["system_fee"] = json!(tx.map(|tx| tx.system_fee().to_string()));
        row["sender"] = json!(sender);
        row["tracked_for_rebroadcast"] = Value::Bool(false);
        return Ok(row);
    }

    // 2. Check live mempool (verified vs unverified).
    let tracked_expiry = match view {
        StatusView::Rpc => system
            .context()
            .pending_local_transaction_expiry_or_prune_at(&tx_hash, current_height),
        #[cfg(any(feature = "admin", feature = "mcp"))]
        StatusView::Inspect => system
            .context()
            .pending_local_transaction_expiry_at(&tx_hash, current_height),
    };
    let tracked_for_rebroadcast = tracked_expiry.is_some();
    let (pool_entry, local_policy) = {
        let mempool = system.mempool();
        let pool = mempool.lock();
        let entry = pool.try_get_with_verified(&tx_hash);
        match view {
            StatusView::Rpc => (entry, None::<Value>),
            #[cfg(any(feature = "admin", feature = "mcp"))]
            StatusView::Inspect => {
                use neo_system::mempool::tx_firewall::OperatorHold;

                // Observe holds and quarantine under the same lock as membership.
                // The mutable quarantine lookup would also purge expired episodes.
                let now = neo_primitives::time_provider::unix_millis();
                let held = if entry.is_none() {
                    system.tx_firewall().operator_hold(&tx_hash, now)
                } else {
                    None
                };
                let quarantined = pool.has_live_quarantine(&tx_hash, now);
                let policy = json!({
                    "held": held.is_some(),
                    "quarantined": quarantined,
                    "hold_expires_at_ms": held.as_ref().and_then(OperatorHold::expires_at_ms),
                    "hold_expires_at_block": held.as_ref().and_then(OperatorHold::expires_at_block),
                    "mempool_verified": entry.as_ref().map(|(_, verified)| *verified),
                });
                (
                    entry.or_else(|| held.map(|h| (h.transaction, h.was_verified))),
                    Some(policy),
                )
            }
        }
    };
    let mut result = if let Some((tx, is_verified)) = pool_entry {
        let vub = tx.valid_until_block();
        let blocks_until_expiry = vub.saturating_sub(current_height);
        json!({
            "txid": tx_hash.to_string(),
            "status": if is_verified { "mempool_verified" } else { "mempool_unverified" },
            "current_height": current_height,
            "valid_until_block": vub,
            "blocks_until_expiry": blocks_until_expiry,
            "network_fee": tx.network_fee().to_string(),
            "system_fee": tx.system_fee().to_string(),
            "sender": tx.sender().map(|s| s.to_string()),
            "tracked_for_rebroadcast": tracked_for_rebroadcast,
        })
    } else {
        // 3. A local submission can leave the pool before its registration
        // expires. Surface the deadline without implying relay or admission.
        let mut row = json!({
            "txid": tx_hash.to_string(),
            "status": if system.is_recently_rejected(&tx_hash) { "recently_rejected" } else { "not_found" },
            "current_height": current_height,
            "tracked_for_rebroadcast": tracked_for_rebroadcast,
        });
        if let Some(expiry) = tracked_expiry {
            row["valid_until_block"] = json!(expiry);
            row["blocks_until_expiry"] = json!(expiry - current_height);
        }
        row
    };
    if let Some(policy) = local_policy {
        if policy["held"] == true {
            result["status"] = json!("held");
        } else if policy["quarantined"] == true {
            result["status"] = json!("quarantined");
        }
        result["local_policy"] = policy;
    }
    Ok(result)
}

type TrialResult = Result<(bool, Value), RpcError>;

// The VM checks its own 200 ms deadline cooperatively. Give it a short
// interval to return an explicit timeout fault. A late success, an unavailable
// worker or no reply at all cannot approve a payment or a signing review.
fn bounded_trial(
    tx: &Transaction,
    view: StoreCache,
    trial: impl FnOnce(&Transaction, &StoreCache) -> TrialResult + Send + 'static,
) -> Result<TrialResult, TrialFailure> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + crate::session::DEFAULT_RPC_VM_TIMEOUT;
    let reply_limit = deadline + Duration::from_millis(10);
    let (finished, result) = run_transaction_trial(tx, view, reply_limit, move |tx, view| {
        let result = trial(tx, view);
        (Instant::now(), result)
    })?;
    if finished >= deadline
        && !matches!(&result, Ok((false, report)) if report["timed_out"] == true)
    {
        return Err(TrialFailure::TimedOut);
    }
    Ok(result)
}

/// Run an operator or Council preview on an owned, disposable snapshot.
/// The caller checks the local firewall. Only a completed trial can be reviewed.
#[cfg(feature = "admin")]
pub(crate) fn simulate_application(
    tx: &Transaction,
    store_cache: StoreCache,
    settings: &neo_protocol::ProtocolSettings,
    work_limit: i64,
) -> TrialResult {
    let settings = settings.clone();
    bounded_trial(tx, store_cache, move |tx, view| {
        simulate_application_with_timeout(
            tx,
            view,
            &settings,
            work_limit,
            crate::session::DEFAULT_RPC_VM_TIMEOUT,
        )
    })
    .map_err(|_| internal_error("Application trial unavailable"))?
}

fn simulate_application_with_timeout(
    tx: &Transaction,
    store_cache: &StoreCache,
    settings: &neo_protocol::ProtocolSettings,
    work_limit: i64,
    timeout: std::time::Duration,
) -> Result<(bool, Value), RpcError> {
    let tx_arc: Arc<dyn neo_primitives::Verifiable> = Arc::new(tx.clone());
    let persisting_block =
        crate::session::Session::dummy_persisting_block_for_snapshot(store_cache, settings)?;
    let mut engine = ApplicationEngine::new(
        TriggerType::Application,
        Some(tx_arc),
        store_cache.data_cache_arc(),
        Some(persisting_block),
        settings.clone(),
        tx.system_fee(),
        None,
        neo_execution::native::composition::default_native_services(),
    )
    .map_err(|err| internal_error(err.to_string()))?;
    let rpc_gas_capped = engine.cap_rpc_execution_gas(work_limit);
    engine
        .load_script(tx.script().to_vec(), CallFlags::ALL, None)
        .map_err(|err| internal_error(err.to_string()))?;
    engine.set_execution_deadline(Some(std::time::Instant::now() + timeout));
    engine.execute_allow_fault();
    let halted = engine.state() == VmState::HALT;
    let vmstate = if halted { "HALT" } else { "FAULT" };
    let gas_consumed = engine.fee_consumed();
    let system_fee_sufficient = tx.system_fee() >= gas_consumed;
    let exception = engine
        .fault_exception()
        .map(crate::application_logs::csharp_fault_exception_message);
    Ok((
        halted && system_fee_sufficient,
        json!({
            "vmstate": vmstate,
            "timed_out": engine.execution_timed_out(),
            "gasconsumed": gas_consumed.to_string(),
            "system_fee_sufficient": system_fee_sufficient,
            "rpc_gas_capped": rpc_gas_capped,
            "exception": exception,
        }),
    ))
}

/// Validates a signed raw Neo N3 transaction against the node's anomaly firewall,
/// pool admission rules and optional read-only VM
/// `Application` dry-run **without** inserting into the mempool or broadcasting
/// to P2P peers (`testmempoolaccept` equivalent for offline HSM/MPC withdrawal
/// pipelines).
pub(crate) fn validate_raw_transaction(
    server: &RpcServer,
    params: &[Value],
) -> Result<Value, RpcError> {
    let settings = server.system_ref().settings();
    let trial_settings = settings.clone();
    let work_limit = server.settings().max_gas_invoke;
    validate_with(
        server,
        params,
        |check, snapshot| check.verify(snapshot.data_cache(), settings),
        move |tx, snapshot| {
            simulate_application_with_timeout(
                tx,
                snapshot,
                &trial_settings,
                work_limit,
                crate::session::DEFAULT_RPC_VM_TIMEOUT,
            )
        },
    )
}

fn validate_with(
    server: &RpcServer,
    params: &[Value],
    verify: impl FnOnce(
        neo_system::mempool::memory_pool::TransactionPreflight<'_>,
        &StoreCache,
    ) -> VerifyResult,
    trial: impl FnOnce(&Transaction, &StoreCache) -> TrialResult + Send + 'static,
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
    let now = neo_primitives::time_provider::unix_millis();
    let firewall_match = system.tx_firewall().check_transaction(&tx, now);
    let retry = firewall_match
        .as_ref()
        .and_then(|m| witness_retry_after_ms(m, now));

    let store_cache = system.try_read_snapshot().map_err(internal_error)?;
    let ledger = LedgerContract::new();
    let current_height = ledger.current_index(&store_cache).map_err(internal_error)?;
    let already_confirmed = ledger
        .contains_transaction(&store_cache, &tx_hash)
        .map_err(internal_error)?;
    // Match the transaction the VM will actually see. Like sendrawtransaction,
    // the legacy decoder can accept bytes beyond the last witness.
    let key = if !already_confirmed && firewall_match.is_none() {
        let signed = tx
            .try_to_bytes()
            .map_err(|_| invalid_params("Invalid Transaction Format"))?;
        Some((current_height, neo_cryptography::Crypto::sha256(&signed)))
    } else {
        None
    };
    let mut delay = key.and_then(|key| {
        server
            .preflight_timeouts
            .lookup(key, simulate, std::time::Instant::now())
    });
    let mut witness_busy = false;
    let (already_in_mempool, verify_result) =
        if already_confirmed || retry.is_some() || delay.is_some() {
            // A committed transaction wins over a still-visible local deadline.
            // Never run witness verification again during this signed cooldown.
            let in_pool = system.mempool().lock().contains_key(&tx_hash);
            let result = if already_confirmed {
                VerifyResult::AlreadyExists
            } else {
                VerifyResult::UnableToVerify
            };
            (in_pool, result)
        } else {
            // Preserve the independent verification result for manual policy rules.
            let preflight = system.mempool().lock().prepare_preflight(&tx);
            let in_pool = matches!(preflight, Err(VerifyResult::AlreadyInPool));
            let result = match preflight {
                Ok(check) => {
                    let result = verify(check, &store_cache);
                    // Only the verifier reports worker contention. A manual policy
                    // match must retain its own reason and no suggested retry.
                    witness_busy =
                        firewall_match.is_none() && result == VerifyResult::UnableToVerify;
                    result
                }
                Err(result) => result,
            };
            (in_pool, result)
        };

    // An unresolved witness must never trigger an application VM run.
    // Only a real deadline can create a timeout record.
    let local_failure = verify_result == VerifyResult::LocalFailure;
    let mut trial_failure = None;
    let simulation =
        if simulate && key.is_some() && delay.is_none() && !local_failure && !witness_busy {
            match bounded_trial(&tx, store_cache, trial) {
                Ok(result) => Some(result?),
                Err(TrialFailure::Unavailable) => {
                    return Err(internal_error("Application trial view unavailable"));
                }
                Err(reason) => {
                    trial_failure = Some(reason);
                    None
                }
            }
        } else {
            drop(store_cache);
            None
        };
    if let Some(key) = key
        && delay.is_none()
    {
        let timeout = if local_failure {
            Some(preflight::Phase::Witness)
        } else if trial_failure == Some(TrialFailure::TimedOut)
            || simulation
                .as_ref()
                .is_some_and(|(_, result)| result["timed_out"] == true)
        {
            Some(preflight::Phase::Simulation)
        } else {
            None
        };
        delay = timeout.map(|stage| {
            server
                .preflight_timeouts
                .record(key, stage, std::time::Instant::now())
        });
    }

    let sim_ok = simulation.as_ref().is_none_or(|(halted, _)| *halted);
    let valid = firewall_match.is_none()
        && trial_failure.is_none()
        && delay.is_none()
        && verify_result == VerifyResult::Succeed
        && sim_ok;
    let valid_until_block = tx.valid_until_block();
    let blocks_until_expiry = valid_until_block.saturating_sub(current_height);

    let firewall_reason = if retry.is_some() {
        (!already_confirmed).then(|| WITNESS_TIMEOUT_REASON.to_owned())
    } else {
        firewall_match.map(|m| format!("{}: {}", m.target_display, m.reason))
    };
    let mut response = json!({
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
        "firewall_blocked": firewall_reason.is_some(),
        "firewall_reason": firewall_reason,
        "simulation": simulation.map(|(_, v)| v),
    });
    if let Some(retry_after_ms) = retry.filter(|_| !already_confirmed) {
        response["reason"] = json!(WITNESS_TIMEOUT_REASON);
        response["retry_after_ms"] = json!(retry_after_ms);
    } else if let Some(delay) = delay {
        response["reason"] = json!(delay.reason());
        response["retry_after_ms"] = json!(delay.retry_after_ms(std::time::Instant::now()));
    } else if witness_busy || trial_failure == Some(TrialFailure::Busy) {
        // A scheduling hint only. No per-transaction cooldown on worker contention.
        response["reason"] = json!(if witness_busy {
            "preflight_witness_busy"
        } else {
            "preflight_simulation_busy"
        });
        response["retry_after_ms"] = json!(250);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application_logs::ApplicationLogsSettings;
    use neo_cryptography::Base64;
    use neo_protocol::ProtocolSettings;
    use neo_storage::persistence::Store;
    use neo_storage::persistence::providers::MemoryStore;
    use neo_system::NeoSystem;
    use std::sync::Arc;

    #[test]
    fn explicit_asset_filters_never_turn_into_an_unfiltered_scan() {
        let gas = GasToken::contract_hash();
        let filter = TransferFilter::parse(Some(&json!({"assets": []})), 53).unwrap();
        assert!(!filter.matches_asset(gas));
        assert!(TransferFilter::parse(None, 53).unwrap().matches_asset(gas));
        for bad in [
            json!({"asset": "  "}),
            json!({"asset": format!("{gas},")}),
            json!({"assets": [""]}),
            json!({"asset": gas.to_string(), "assets": []}),
            json!({"address": ""}),
            json!({"verified_only": ""}),
        ] {
            assert!(TransferFilter::parse(Some(&bad), 53).is_err(), "{bad}");
        }
    }

    #[test]
    fn standard_verification_uses_the_callers_pinned_manifest() {
        use neo_execution::contract_state::ContractState;

        let store = MemoryStore::new();
        let before = StoreCache::new_from_snapshot(store.snapshot());
        let hash = UInt160::from_bytes(&[0x33; 20]).unwrap();
        let mut contract = ContractState::new_native(42, hash, "Example".to_string());
        contract.manifest.supported_standards = vec!["NEP-17".into()];
        crate::test_support::store_contract_state(
            &mut StoreCache::new_from_snapshot(store.snapshot()),
            &contract,
        );
        let after = StoreCache::new_from_snapshot(store.snapshot());
        assert!(
            !StandardVerifier::new(&before)
                .supports(hash, false)
                .unwrap()
        );
        let mut verifier = StandardVerifier::new(&after);
        assert!(verifier.supports(hash, false).unwrap());
        assert!(!verifier.supports(hash, true).unwrap());
    }

    #[test]
    fn incomplete_transaction_logs_do_not_become_empty_transfer_lists() {
        let store = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
        let mut standards = StandardVerifier::new(&store);
        for malformed in [
            json!({}),
            json!({"executions":[]}),
            json!({"executions":[{"notifications":[]}]}),
            json!({"executions":[{"vmstate":"HALT"}]}),
            json!({"executions":[{"vmstate":"HALT","notifications":{}}]}),
            json!({"executions":[{"vmstate":"HALT","notifications":[]},{"vmstate":"FAULT"}]}),
            json!({"executions":[{"vmstate":"FAULT"},{"vmstate":"HALT","notifications":[]}]}),
            json!({"executions":[{"vmstate":"HALT","notifications":[]},{"vmstate":"HALT","notifications":[]}]}),
            json!({"executions":[{"trigger":"Verification","vmstate":"HALT","notifications":[]}]}),
            json!({"executions":[{"trigger":null,"vmstate":"HALT","notifications":[]}]}),
            json!({"executions":[{"trigger":"OnPersist","vmstate":"FAULT"}]}),
        ] {
            assert!(
                extract_halt_transfers_from_log(
                    &malformed,
                    Some(&UInt256::zero()),
                    53,
                    &TransferFilter::default(),
                    &mut standards,
                    &mut Vec::new(),
                    &mut Vec::new(),
                    &mut 0,
                )
                .is_err(),
                "{malformed}"
            );
        }
    }

    #[test]
    fn notification_budget_never_turns_partial_evidence_into_a_successful_scan() {
        let store = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
        let asset = GasToken::contract_hash();
        let transfer = json!({
            "contract": asset.to_string(),
            "eventname": "Transfer",
            "state": {"type":"Array","value":[
                {"type":"Any"}, {"type":"ByteString","value":"AQEBAQEBAQEBAQEBAQEBAQEBAQE="},
                {"type":"Integer","value":"1"}
            ]}
        });
        let scan = |execution: &Value, filter: &TransferFilter| {
            let mut rows = Vec::new();
            extract_halt_transfers_from_log(
                &json!({"executions":[execution]}),
                Some(&UInt256::zero()),
                53,
                filter,
                &mut StandardVerifier::new(&store),
                &mut rows,
                &mut Vec::new(),
                &mut 0,
            )
            .map(|()| rows)
        };
        let all = TransferFilter::default();
        let mut receipt = json!({"vmstate":"HALT", "notifications":[transfer]});
        assert_eq!(scan(&receipt, &all).unwrap().len(), 1);
        receipt["notifications_truncated"] = json!(true);
        assert!(scan(&receipt, &all).is_err(), "known missing suffix");
        receipt["notifications_truncated"] = json!("false");
        assert!(scan(&receipt, &all).is_err(), "invalid completeness flag");
        receipt
            .as_object_mut()
            .unwrap()
            .remove("notifications_truncated");
        receipt["stack"] = json!(["x".repeat(2 * 1024 * 1024)]);
        assert!(scan(&receipt, &all).is_err(), "ambiguous legacy budget");
        receipt["notifications_truncated"] = json!(false);
        assert_eq!(scan(&receipt, &all).unwrap().len(), 1);
        receipt["stack"] = json!([]);

        let mut missing = transfer.clone();
        missing["state"]["value"][2] = json!("error: item size limit exceeded");
        receipt["notifications"] = json!([transfer, missing]);
        assert!(
            scan(&receipt, &all).is_err(),
            "failed to render a transfer argument"
        );
        // A truncated argument on another contract cannot hide a matched GAS
        // event. A FAULT log also has no committed transfers to recover.
        receipt["notifications"][1]["contract"] = json!(NeoToken::contract_hash().to_string());
        let gas = TransferFilter {
            assets: Some(HashSet::from([asset])),
            ..Default::default()
        };
        assert_eq!(scan(&receipt, &gas).unwrap().len(), 1);
        receipt["vmstate"] = json!("FAULT");
        receipt["notifications_truncated"] = json!(true);
        assert!(scan(&receipt, &all).unwrap().is_empty());
    }

    #[test]
    fn failed_executions_count_once_per_transaction() {
        let mut faulted = 0;
        let store = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
        let mut standards = StandardVerifier::new(&store);
        extract_halt_transfers_from_log(
            &json!({"executions": [{"vmstate": "FAULT"}, {"vmstate": "FAULT"}]}),
            Some(&UInt256::zero()),
            53,
            &TransferFilter::default(),
            &mut standards,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut faulted,
        )
        .unwrap();
        assert_eq!(faulted, 1);
    }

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
        let store = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
        let mut standards = StandardVerifier::new(&store);
        extract_halt_transfers_from_log(
            &halt_log,
            Some(&tx_halt),
            53,
            &default_filter,
            &mut standards,
            &mut nep17,
            &mut nep11,
            &mut faulted,
        )
        .unwrap();
        extract_halt_transfers_from_log(
            &fault_log,
            Some(&tx_fault),
            53,
            &default_filter,
            &mut standards,
            &mut nep17,
            &mut nep11,
            &mut faulted,
        )
        .unwrap();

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

        // Older native persist handlers left the initial BREAK state in the
        // block log. The same state in an application log is never final.
        for trigger in ["OnPersist", "PostPersist"] {
            let mut legacy = halt_log.clone();
            legacy["executions"][0]["trigger"] = json!(trigger);
            legacy["executions"][0]["vmstate"] = json!("BREAK");
            let mut native = Vec::new();
            extract_halt_transfers_from_log(
                &legacy,
                None,
                53,
                &default_filter,
                &mut standards,
                &mut native,
                &mut Vec::new(),
                &mut 0,
            )
            .expect("legacy native log");
            assert_eq!(native.len(), 1);
            assert!(native[0]["txid"].is_null());
            assert!(
                extract_halt_transfers_from_log(
                    &legacy,
                    Some(&tx_halt),
                    53,
                    &default_filter,
                    &mut standards,
                    &mut Vec::new(),
                    &mut Vec::new(),
                    &mut 0,
                )
                .is_err()
            );
        }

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
        )
        .unwrap();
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
        )
        .unwrap();
        assert_eq!(filtered17.len(), 1);
        assert!(
            filtered11.is_empty(),
            "verified_only must filter out non-standard contracts"
        );

        let struct_log = json!({
            "txid": tx_halt.to_string(),
            "executions": [{
                "trigger": "Application",
                "vmstate": "HALT",
                "notifications": [{
                    "contract": asset17,
                    "eventname": "Transfer",
                    "state": {
                        "type": "Struct",
                        "value": [
                            { "type": "ByteString", "value": Base64::encode(from.as_byte_slice()) },
                            { "type": "ByteString", "value": Base64::encode(to.as_byte_slice()) },
                            { "type": "Integer", "value": "42" }
                        ]
                    }
                }]
            }]
        });
        let mut struct17 = Vec::new();
        let mut struct11 = Vec::new();
        extract_halt_transfers_from_log(
            &struct_log,
            Some(&tx_halt),
            53,
            &default_filter,
            &mut standards,
            &mut struct17,
            &mut struct11,
            &mut faulted,
        )
        .unwrap();
        assert_eq!(struct17.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validate_raw_transaction_checks_tx_without_mutating_mempool() {
        let mut settings = ProtocolSettings::testnet();
        settings.seed_list.clear();
        let system = NeoSystem::new(settings, None, None).expect("system");
        let server = RpcServer::new(system.clone(), Default::default());

        let mut tx = Transaction::new();
        tx.set_valid_until_block(100);
        tx.set_system_fee(1_000_000);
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
        assert_eq!(res["simulation"]["timed_out"], false);
        // Strictly read-only: must never touch mempool or local tracker.
        assert_eq!(system.mempool().lock().count(), 0);
        assert_eq!(system.tracked_local_tx_count(), 0);

        let bad_err = validate_raw_transaction(&server, &[Value::String("not-valid-b64!".into())])
            .expect_err("malformed base64 must return invalid params");
        assert_eq!(bad_err.code(), RpcError::invalid_params().code());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn witness_cooldown_preflight_defers_only_until_release_or_confirmation() {
        use crate::test_support::{
            build_signed_transaction, mint_gas, persist_transaction_record, test_system,
        };
        use neo_primitives::time_provider::unix_millis;
        use neo_system::mempool::tx_firewall::{
            BlacklistDimension, WITNESS_BAN_TTL_MS, WitnessPhase,
        };
        use neo_wallets::KeyPair;

        let system = test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = KeyPair::from_private_key(&[7; 32]).unwrap();
        let mut store = system.context().store_snapshot_cache();
        mint_gas(
            &mut store,
            system.settings(),
            key.get_script_hash(),
            BigInt::from(500_000_000),
        );
        store.try_commit().unwrap();
        let tx = build_signed_transaction(system.settings(), &key, 6, 1_000_000);
        let check = |simulate| {
            validate_raw_transaction(
                &server,
                &[json!(Base64::encode(tx.to_bytes())), Value::Bool(simulate)],
            )
            .unwrap()
        };
        let firewall = system.tx_firewall();
        let lease = firewall
            .record_witness_timeout(&tx, WitnessPhase::Proposal, unix_millis() - 10_000)
            .unwrap();
        for simulate in [true, false] {
            let deferred = check(simulate);
            assert_eq!(deferred["verify_result"], "UnableToVerify");
            assert_eq!(deferred["valid"], false);
            assert_eq!(deferred["firewall_blocked"], true);
            assert_eq!(deferred["firewall_reason"], "witness_timeout");
            assert_eq!(deferred["reason"], "witness_timeout");
            assert!(
                (1..=WITNESS_BAN_TTL_MS - 10_000)
                    .contains(&deferred["retry_after_ms"].as_u64().unwrap())
            );
            assert!(deferred["simulation"].is_null());
            assert!(!deferred.to_string().contains(&lease.witness_digest));
        }
        assert!(firewall.release_witness_ban(&tx.hash(), lease.id, unix_millis()));
        let released = check(true);
        assert_eq!(released["verify_result"], "Succeed");
        assert_eq!(released["simulation"]["vmstate"], "HALT");
        assert_eq!(released["valid"], true);
        assert!(released.get("retry_after_ms").is_none());

        let target = BlacklistDimension::TxHash(tx.hash());
        firewall.blacklist(
            target,
            WITNESS_BAN_TTL_MS,
            "manual",
            "operator",
            false,
            unix_millis(),
        );
        let manual = check(true);
        assert_eq!(manual["verify_result"], "Succeed");
        assert_eq!(manual["valid"], false);
        assert!(manual["simulation"].is_null());
        assert_eq!(
            manual["firewall_reason"],
            format!("{}: manual", target.display_spec())
        );
        assert!(manual.get("retry_after_ms").is_none());
        let busy = validate_with(
            &server,
            &[json!(Base64::encode(tx.to_bytes()))],
            |_, _| VerifyResult::UnableToVerify,
            |_, _| panic!("a manual policy block must skip application execution"),
        )
        .unwrap();
        assert_eq!(busy["verify_result"], "UnableToVerify");
        assert_eq!(busy["firewall_blocked"], true);
        assert_eq!(busy["firewall_reason"], manual["firewall_reason"]);
        assert!(busy.get("reason").is_none());
        assert!(busy.get("retry_after_ms").is_none());
        assert!(firewall.unblacklist(&target));

        // A committed transaction wins even before the local lease is pruned.
        firewall
            .record_witness_timeout(&tx, WitnessPhase::Admission, unix_millis())
            .unwrap();
        persist_transaction_record(&mut system.context().store_snapshot_cache(), &tx, 1);
        let confirmed = check(true);
        assert_eq!(confirmed["already_confirmed"], true);
        assert_eq!(confirmed["verify_result"], "AlreadyExists");
        assert!(confirmed.get("retry_after_ms").is_none());
        assert!(confirmed["simulation"].is_null());
        assert_eq!(system.tracked_local_tx_count(), 0);
        assert_eq!(system.mempool().lock().count(), 0);
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn busy_preflight_witness_skips_simulation_without_recording_a_timeout() {
        use crate::test_support::{build_signed_transaction, mint_gas, test_system};
        let system = test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = neo_wallets::KeyPair::from_private_key(&[7; 32]).unwrap();
        let mut store = system.context().store_snapshot_cache();
        mint_gas(
            &mut store,
            system.settings(),
            key.get_script_hash(),
            BigInt::from(500_000_000),
        );
        store.try_commit().unwrap();
        drop(store);
        let tx = build_signed_transaction(system.settings(), &key, 8, 1_000_000);
        let raw = json!(Base64::encode(tx.to_bytes()));
        for simulate in [true, false] {
            let result = validate_with(
                &server,
                &[raw.clone(), json!(simulate)],
                |_, _| VerifyResult::UnableToVerify,
                |_, _| panic!("a busy witness worker must not start application execution"),
            )
            .unwrap();
            assert_eq!(result["verify_result"], "UnableToVerify");
            assert_eq!(result["valid"], false);
            assert_eq!(result["firewall_blocked"], false);
            assert!(result["firewall_reason"].is_null());
            assert!(result["simulation"].is_null());
            assert_eq!(result["reason"], "preflight_witness_busy");
            assert_eq!(result["retry_after_ms"], 250);
        }

        // Capacity can return immediately. The hint must never defer a real retry.
        let ready = validate_raw_transaction(&server, &[raw]).unwrap();
        assert_eq!(ready["valid"], true);
        assert_eq!(ready["simulation"]["vmstate"], "HALT");
        assert!(ready.get("reason").is_none());
        assert!(ready.get("retry_after_ms").is_none());
        assert_eq!(system.context().witness_timeouts_total(), 0);
        assert_eq!(system.tx_firewall().revision(), 0);
        assert_eq!(system.mempool().lock().count(), 0);
        assert_eq!(system.tracked_local_tx_count(), 0);
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn read_only_witness_timeout_skips_the_trial_and_cannot_ban_a_payment() {
        use crate::test_support::{build_signed_transaction, mint_gas, test_system};
        let system = test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = neo_wallets::KeyPair::from_private_key(&[7; 32]).unwrap();
        let mut store = system.context().store_snapshot_cache();
        mint_gas(
            &mut store,
            system.settings(),
            key.get_script_hash(),
            BigInt::from(500_000_000),
        );
        store.try_commit().unwrap();
        drop(store);
        let tx = build_signed_transaction(system.settings(), &key, 7, 1_000_000);
        let raw = json!(Base64::encode(tx.to_bytes()));
        let result = validate_with(
            &server,
            std::slice::from_ref(&raw),
            |_, _| VerifyResult::LocalFailure,
            |_, _| panic!("a timed-out preflight must stop before application execution"),
        )
        .unwrap();
        assert_eq!(result["verify_result"], "LocalFailure");
        for sample in [
            result,
            validate_with(
                &server,
                &[raw, json!(false)],
                |_, _| panic!("deferred witness validation"),
                |_, _| panic!("no simulation"),
            )
            .unwrap(),
        ] {
            assert_eq!(sample["valid"], false);
            assert!(sample["simulation"].is_null());
            assert_eq!(sample["firewall_blocked"], false);
            assert_eq!(sample["reason"], "preflight_witness_timeout");
            assert!((1..=5_000).contains(&sample["retry_after_ms"].as_u64().unwrap()));
        }
        assert_eq!(system.tx_firewall().active_count(), 0);
        assert_eq!(system.tx_firewall().revision(), 0);
        assert_eq!(system.mempool().lock().count(), 0);
        assert_eq!(
            system.mempool().lock().try_add(
                tx,
                system.store_cache().data_cache(),
                system.settings()
            ),
            VerifyResult::Succeed
        );
        assert_eq!(system.tracked_local_tx_count(), 0);
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn read_only_application_timeout_only_defers_the_identical_simulated_preflight() {
        use crate::test_support::{
            build_signed_transaction, persist_transaction_record, test_system,
        };
        let system = test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = neo_wallets::KeyPair::from_private_key(&[7; 32]).unwrap();
        let tx = build_signed_transaction(system.settings(), &key, 8, 1_000_000);
        let params = [json!(Base64::encode(tx.to_bytes()))];
        let settings = system.settings().clone();
        let initial = validate_with(
            &server,
            &params,
            |_, _| VerifyResult::Succeed,
            move |tx, store| {
                simulate_application_with_timeout(
                    tx,
                    store,
                    &settings,
                    tx.system_fee(),
                    std::time::Duration::ZERO,
                )
            },
        )
        .unwrap();
        assert_eq!(initial["simulation"]["timed_out"], true);
        assert_eq!(initial["valid"], false);
        assert_eq!(initial["reason"], "preflight_simulation_timeout");
        let repeated = validate_with(
            &server,
            &params,
            |_, _| panic!("skip expensive work"),
            |_, _| panic!("skip duplicate trial"),
        )
        .unwrap();
        assert_eq!(repeated["verify_result"], "UnableToVerify");
        assert_eq!(repeated["reason"], initial["reason"]);
        assert!(
            repeated["retry_after_ms"].as_u64().unwrap()
                <= initial["retry_after_ms"].as_u64().unwrap()
        );
        assert_eq!(repeated["valid"], false);
        assert!(repeated["simulation"].is_null());
        let no_trial = validate_with(
            &server,
            &[params[0].clone(), json!(false)],
            |_, _| VerifyResult::Succeed,
            |_, _| unreachable!(),
        )
        .unwrap();
        assert_eq!(no_trial["valid"], true);
        assert!(no_trial.get("retry_after_ms").is_none());
        // The legacy decoder accepts trailing bytes. They are not part of
        // the signed transaction or the cache identity.
        let mut padded = tx.to_bytes();
        padded.push(0);
        let same = validate_raw_transaction(&server, &[json!(Base64::encode(padded))]).unwrap();
        assert_eq!(same["reason"], initial["reason"]);
        let mut other = tx.clone();
        other.set_witnesses(vec![neo_protocol::payloads::Witness::empty()]);
        assert_eq!(other.hash(), tx.hash());
        let changed =
            validate_raw_transaction(&server, &[json!(Base64::encode(other.to_bytes()))]).unwrap();
        assert_eq!(changed["simulation"]["vmstate"], "HALT");
        assert!(changed.get("retry_after_ms").is_none());
        persist_transaction_record(&mut system.context().store_snapshot_cache(), &tx, 1);
        let confirmed = validate_with(
            &server,
            &params,
            |_, _| panic!("already verified on chain"),
            |_, _| panic!("use the recorded execution"),
        )
        .unwrap();
        assert!(confirmed["simulation"].is_null());
        assert_eq!(confirmed["verify_result"], "AlreadyExists");
        assert!(confirmed.get("retry_after_ms").is_none());
        assert_eq!(system.tx_firewall().active_count(), 0);
        assert_eq!(system.mempool().lock().count(), 0);
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stalled_application_trial_cannot_approve_a_payment_or_clear_the_delay() {
        use crate::test_support::{build_signed_transaction, test_system};
        use std::time::{Duration, Instant};
        let system = test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = neo_wallets::KeyPair::from_private_key(&[7; 32]).unwrap();
        let tx = build_signed_transaction(system.settings(), &key, 60, 1_000_000);
        let raw = json!(Base64::encode(tx.to_bytes()));
        let (release, wait) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let start = Instant::now();
        let result = validate_with(
            &server,
            std::slice::from_ref(&raw),
            |_, _| VerifyResult::Succeed,
            move |_, _| {
                let _ = wait.recv_timeout(Duration::from_secs(3));
                let _ = done.send(());
                Ok((true, json!({"vmstate":"HALT","timed_out":false})))
            },
        )
        .unwrap();
        assert_eq!(result["valid"], false);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(result["reason"], "preflight_simulation_timeout");
        assert_eq!(result["verify_result"], "Succeed");
        assert!(result["simulation"].is_null());
        assert_eq!(result["firewall_blocked"], false);
        assert!((1..=5_000).contains(&result["retry_after_ms"].as_u64().unwrap()));
        let skipped = validate_with(
            &server,
            &[raw.clone(), json!(false)],
            |_, _| VerifyResult::Succeed,
            |_, _| panic!("admission only"),
        )
        .unwrap();
        assert_eq!(skipped["valid"], true);
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(1)).unwrap();
        let retry = validate_with(
            &server,
            &[raw],
            |_, _| panic!("the late result must not clear the delay"),
            |_, _| panic!("the late result must not trigger another trial"),
        )
        .unwrap();
        assert_eq!(retry["reason"], "preflight_simulation_timeout");
        assert_eq!(retry["valid"], false);
        assert_eq!(system.tx_firewall().active_count(), 0);
        assert_eq!(system.mempool().lock().count(), 0);
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_application_trial_is_deferred_without_a_negative_cache_entry() {
        use crate::test_support::{build_signed_transaction, test_system};
        use std::time::Duration;
        let system = test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = neo_wallets::KeyPair::from_private_key(&[7; 32]).unwrap();
        let tx = build_signed_transaction(system.settings(), &key, 61, 1_000_000);
        let params = [json!(Base64::encode(tx.to_bytes()))];
        let (release, wait) = std::sync::mpsc::channel();
        let (entered, pending) = std::sync::mpsc::channel();
        let check = || {
            validate_with(
                &server,
                &params,
                |_, _| VerifyResult::Succeed,
                |_, _| Ok((true, json!({"vmstate":"HALT","timed_out":false}))),
            )
            .unwrap()
        };
        let busy = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                validate_with(
                    &server,
                    &params,
                    |_, _| VerifyResult::Succeed,
                    move |_, _| {
                        entered.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(3)).unwrap();
                        Ok((true, json!({"vmstate":"HALT","timed_out":false})))
                    },
                )
                .unwrap()
            });
            pending.recv_timeout(Duration::from_secs(2)).unwrap();
            let duplicate = check();
            release.send(()).unwrap();
            assert_eq!(first.join().unwrap()["valid"], true);
            duplicate
        });
        assert_eq!(busy["reason"], "preflight_simulation_busy");
        assert_eq!(busy["retry_after_ms"], 250);
        assert_eq!(busy["valid"], false);
        assert!(busy["simulation"].is_null());
        assert_eq!(busy["verify_result"], "Succeed");
        assert_eq!(check()["valid"], true);
        assert_eq!(system.tx_firewall().active_count(), 0);
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn preflight_contract_fault_remains_repeatable_without_a_delay() {
        use crate::test_support::{build_signed_transaction, test_system};
        let system = test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = neo_wallets::KeyPair::from_private_key(&[7; 32]).unwrap();
        let mut tx = build_signed_transaction(system.settings(), &key, 8, 1_000_000);
        tx.set_script(vec![neo_vm::OpCode::ABORT as u8]);
        let params = [json!(Base64::encode(tx.to_bytes()))];
        for _ in 0..2 {
            let result = validate_raw_transaction(&server, &params).unwrap();
            assert_eq!(result["valid"], false);
            assert_eq!(result["simulation"]["vmstate"], "FAULT");
            assert_eq!(result["simulation"]["timed_out"], false);
            assert!(result.get("reason").is_none());
            assert!(result.get("retry_after_ms").is_none());
        }
        assert_eq!(system.tx_firewall().active_count(), 0);
        system.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dry_run_distinguishes_local_timeout_from_contract_fault() {
        use neo_vm::OpCode;
        use std::time::Duration;

        let system = crate::test_support::test_system();
        let normal = crate::session::DEFAULT_RPC_VM_TIMEOUT;
        for (opcode, timeout, state, timed_out) in [
            (OpCode::PUSH1, Duration::ZERO, "FAULT", true),
            (OpCode::ABORT, normal, "FAULT", false),
            (OpCode::PUSH1, normal, "HALT", false),
        ] {
            let mut tx = Transaction::new();
            tx.set_system_fee(1_000_000);
            tx.set_script(vec![opcode as u8]);
            let view = system.try_read_snapshot().unwrap();
            let (ok, result) = simulate_application_with_timeout(
                &tx,
                &view,
                system.settings(),
                tx.system_fee(),
                timeout,
            )
            .unwrap();
            assert_eq!(result["vmstate"], state, "{result}");
            assert_eq!(result["timed_out"], timed_out, "{result}");
            assert_eq!(ok, state == "HALT");
        }
        system.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dry_run_gas_left_uses_the_signed_transaction_budget() {
        use crate::test_support::{build_signed_transaction_custom, mint_gas};
        use neo_vm::{OpCode, ScriptBuilder};
        use neo_wallets::KeyPair;

        let system = crate::test_support::test_system();
        let settings = system.settings();
        let key = KeyPair::from_private_key(&[7; 32]).unwrap();
        let mut store = system.context().store_snapshot_cache();
        mint_gas(
            &mut store,
            settings,
            key.get_script_hash(),
            BigInt::from(500_000_000),
        );
        store.try_commit().unwrap();
        let mut script = ScriptBuilder::new();
        script.emit_syscall("System.Runtime.GasLeft").unwrap();
        script.emit_push_int(5_000_000);
        script.emit_opcode(OpCode::GT);
        script.emit_opcode(OpCode::ASSERT);
        let script = script.to_array();
        for (budget, cap, expected) in [
            (0, 100_000_000, "FAULT"),
            (1_000_000, 100_000_000, "FAULT"),
            (10_000_000, 100_000_000, "HALT"),
            (10_000_000, 10_000_000, "HALT"),
            (10_000_000, 100_000, "HALT"),
            (10_000_000, 1, "FAULT"),
        ] {
            let server = RpcServer::new(
                system.clone(),
                crate::rpc_server_settings::RpcServerConfig {
                    max_gas_invoke: cap,
                    ..Default::default()
                },
            );
            let tx = build_signed_transaction_custom(
                settings,
                &key,
                1,
                budget,
                100_000_000,
                script.clone(),
            );
            let result =
                validate_raw_transaction(&server, &[json!(Base64::encode(tx.to_bytes()))]).unwrap();
            assert_eq!(result["verify_result"], "Succeed");
            assert_eq!(
                result["simulation"]["vmstate"], expected,
                "budget {budget}: {result}"
            );
            assert_eq!(result["simulation"]["rpc_gas_capped"], cap < budget);
            assert_eq!(result["valid"], expected == "HALT");
        }
        assert_eq!(system.mempool().lock().count(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fee_info_preserves_fractional_policy_prices_across_faun() {
        use neo_storage::{StorageItem, StorageKey};
        let mut settings = ProtocolSettings::mainnet();
        settings.seed_list.clear();
        let faun = settings.hardforks[&Hardfork::HfFaun];
        let system = crate::test_support::test_system_with(settings);
        let server = RpcServer::new(system.clone(), Default::default());
        for (height, stored, expected) in [
            (faun - 1, 30_i64, 30 * FEE_FACTOR),
            (faun, 30 * FEE_FACTOR, 30 * FEE_FACTOR),
            (faun + 1, 12345, 12345),
            (faun + 2, 1, 1),
        ] {
            let mut store = system.context().store_snapshot_cache();
            LedgerContract::new()
                .set_current_block_state(store.data_cache(), &UInt256::zero(), height)
                .unwrap();
            store
                .try_update(
                    StorageKey::create(PolicyContract::ID, PolicyContract::PREFIX_EXEC_FEE_FACTOR),
                    StorageItem::from_bytes(stored.to_le_bytes().to_vec()),
                )
                .unwrap();
            store.try_commit().unwrap();
            let fees = get_fee_info(&server, &[]).unwrap();
            assert_eq!(fees["current_height"], height);
            assert_eq!(fees["exec_fee_factor"], expected / FEE_FACTOR);
            assert_eq!(fees["exec_fee_factor_with_decimals"], expected);
            assert_eq!(fees["exec_fee_factor_scale"], FEE_FACTOR);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fee_info_distinguishes_absent_policy_values_from_invalid_values() {
        use neo_storage::{StorageItem, StorageKey};
        let system = crate::test_support::test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        for (prefix, field, value) in [
            (
                PolicyContract::PREFIX_STORAGE_PRICE,
                "storage_price",
                25_000u32,
            ),
            (21, "milliseconds_per_block", 4_000),
            (22, "max_valid_until_block_increment", 99),
        ] {
            let key = StorageKey::create(PolicyContract::ID, prefix);
            let set = |bytes| {
                let mut store = system.context().store_snapshot_cache();
                let item = StorageItem::from_bytes(bytes);
                if store.get(&key).is_some() {
                    store.try_update(key.clone(), item).unwrap();
                } else {
                    store.try_add(key.clone(), item).unwrap();
                }
                store.try_commit().unwrap();
            };
            for invalid in [vec![0xff], vec![0]] {
                set(invalid);
                assert!(get_fee_info(&server, &[]).is_err(), "{field}");
            }
            set(value.to_le_bytes().to_vec());
            assert_eq!(get_fee_info(&server, &[]).unwrap()[field], value);
        }
        let fees = get_fee_info(&server, &[]).unwrap();
        assert_eq!(fees["recommended_valid_until_block"], 99);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn validation_reserves_pending_fees_and_honors_replacement_without_pool_changes() {
        use crate::test_support::{build_signed_transaction, mint_gas, sign_transaction};
        use neo_protocol::payloads::{TransactionAttribute, conflicts::Conflicts};
        use neo_wallets::KeyPair;

        let system = crate::test_support::test_system();
        let settings = system.settings();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = KeyPair::from_private_key(&[7; 32]).unwrap();
        let mut store = system.context().store_snapshot_cache();
        mint_gas(
            &mut store,
            settings,
            key.get_script_hash(),
            BigInt::from(150_000_000),
        );
        store.try_commit().unwrap();
        let pending = build_signed_transaction(settings, &key, 1, 1000);
        let mut next = build_signed_transaction(settings, &key, 2, 1000);
        let check = |tx: &Transaction| {
            validate_raw_transaction(
                &server,
                &[json!(Base64::encode(tx.to_bytes())), json!(false)],
            )
            .unwrap()
        };
        assert_eq!(check(&next)["valid"], true);
        let snapshot = system.try_read_snapshot().unwrap();
        let pool = system.mempool();
        assert_eq!(
            pool.lock()
                .try_add(pending.clone(), snapshot.data_cache(), settings),
            VerifyResult::Succeed
        );
        let duplicate = check(&pending);
        assert_eq!(duplicate["already_in_mempool"], true);
        assert_eq!(duplicate["verify_result"], "AlreadyInPool");
        let exceeds_balance = check(&next);
        assert_eq!(exceeds_balance["verify_result"], "InsufficientFunds");
        assert_eq!(exceeds_balance["valid"], false);
        assert_eq!(
            pool.lock()
                .try_add(next.clone(), snapshot.data_cache(), settings),
            VerifyResult::InsufficientFunds
        );
        next.set_attributes(vec![TransactionAttribute::Conflicts(Conflicts {
            hash: pending.hash(),
        })]);
        sign_transaction(&mut next, settings, &key);
        assert_eq!(check(&next)["verify_result"], "HasConflicts");
        next.set_network_fee(pending.network_fee() + 1);
        sign_transaction(&mut next, settings, &key);
        assert_eq!(check(&next)["valid"], true);
        assert_eq!(pool.lock().count(), 1);
        assert!(pool.lock().contains_key(&pending.hash()));
        assert!(!pool.lock().contains_key(&next.hash()));
        assert_eq!(system.tracked_local_tx_count(), 0);
        assert_eq!(
            pool.lock().try_add(next, snapshot.data_cache(), settings),
            VerifyResult::Succeed
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rebroadcast_status_expires_at_the_queried_ledger_height() {
        use crate::test_support::build_signed_transaction;
        use neo_wallets::KeyPair;

        let system = crate::test_support::test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = KeyPair::from_private_key(&[7; 32]).unwrap();
        let status =
            |hash: UInt256| get_transaction_status(&server, &[json!(hash.to_string())]).unwrap();
        let absent = build_signed_transaction(system.settings(), &key, 1, 1000);
        let queued = build_signed_transaction(system.settings(), &key, 2, 1000);
        for tx in [&absent, &queued] {
            system.track_local_transaction(tx.hash(), tx.valid_until_block());
            let result = status(tx.hash());
            assert_eq!(result["tracked_for_rebroadcast"], true);
            assert_eq!(result["valid_until_block"], tx.valid_until_block());
            assert_eq!(result["blocks_until_expiry"], tx.valid_until_block());
            #[cfg(feature = "mcp")]
            {
                let read = transaction_status(&system, tx.hash(), StatusView::Inspect).unwrap();
                assert_eq!(read["status"], "not_found");
                assert_eq!(read["valid_until_block"], result["valid_until_block"]);
                assert_eq!(read["blocks_until_expiry"], result["blocks_until_expiry"]);
                assert!(read["local_policy"]["mempool_verified"].is_null());
            }
        }
        assert!(system.mempool().lock().insert_unverified(queued.clone()));
        for (tx, height, expected) in [
            (&absent, 1, "not_found"),
            (&queued, 2, "mempool_unverified"),
        ] {
            let mut store = system.context().store_snapshot_cache();
            LedgerContract::new()
                .set_current_block_state(store.data_cache(), &UInt256::zero(), height)
                .unwrap();
            store.try_commit().unwrap();
            #[cfg(feature = "mcp")]
            {
                let read = transaction_status(&system, tx.hash(), StatusView::Inspect).unwrap();
                assert_eq!(read["tracked_for_rebroadcast"], false);
                assert!(system.is_local_transaction_tracked(&tx.hash()));
            }
            let result = status(tx.hash());
            assert_eq!(result["current_height"], height);
            assert_eq!(result["status"], expected);
            assert_eq!(result["tracked_for_rebroadcast"], false);
            assert!(!system.is_local_transaction_tracked(&tx.hash()));
            if expected == "not_found" {
                assert!(result.get("valid_until_block").is_none());
                assert!(result.get("blocks_until_expiry").is_none());
            } else {
                assert_eq!(result["blocks_until_expiry"], 0);
            }
        }
        assert_eq!(system.tracked_local_tx_count(), 0);
    }

    fn funded_rebroadcast_pool() -> (Arc<NeoSystem>, impl Fn(u32, u32) -> Transaction) {
        use crate::test_support::{build_signed_transaction, mint_gas, sign_transaction};
        use neo_wallets::KeyPair;

        let system = crate::test_support::test_system();
        let settings = system.settings();
        let key = KeyPair::from_private_key(&[7; 32]).unwrap();
        let mut store = system.context().store_snapshot_cache();
        mint_gas(
            &mut store,
            settings,
            key.get_script_hash(),
            BigInt::from(300_i64 * 100_000_000),
        );
        store.try_commit().unwrap();
        let template = build_signed_transaction(settings, &key, 0, 1000);
        let node = Arc::clone(&system);
        (system, move |nonce, expiry| {
            let mut tx = template.clone();
            tx.set_nonce(nonce);
            tx.set_valid_until_block(expiry);
            sign_transaction(&mut tx, node.settings(), &key);
            tx
        })
    }

    fn track_verified(system: &NeoSystem, snapshot: &StoreCache, tx: Transaction) -> UInt256 {
        let hash = tx.hash();
        let expiry = tx.valid_until_block();
        assert_eq!(
            system
                .mempool()
                .lock()
                .try_add(tx, snapshot.data_cache(), system.settings()),
            VerifyResult::Succeed
        );
        system.track_local_transaction(hash, expiry);
        hash
    }

    #[cfg(feature = "mcp")]
    #[tokio::test]
    async fn agent_status_distinguishes_local_policy_without_rpc_or_pool_changes() {
        let (system, signed) = funded_rebroadcast_pool();
        let snapshot = system.try_read_snapshot().unwrap();
        let hash = track_verified(&system, &snapshot, signed(1, 80));
        track_verified(&system, &snapshot, signed(2, 90));
        let pool = system.mempool();
        let read = || {
            let single = crate::agent_exchange::call(
                &system,
                None,
                "neo_get_transaction_status",
                &json!({"tx_hash":hash.to_string()}),
            )
            .unwrap();
            let batch = crate::agent_exchange::call(
                &system,
                None,
                "neo_get_transaction_statuses",
                &json!({"tx_hashes":[hash.to_string()]}),
            )
            .unwrap();
            assert_eq!(batch["statuses"][0], single);
            single
        };
        assert_eq!(read()["status"], "mempool_verified");
        let now = neo_primitives::time_provider::unix_millis();
        #[cfg(feature = "admin")]
        {
            use neo_system::mempool::{QuarantineConfig, QuarantineMetadata};
            pool.lock()
                .configure_quarantine(
                    QuarantineConfig {
                        automatic_enabled: true,
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
            pool.lock()
                .quarantine_transaction(
                    QuarantineMetadata {
                        transaction_hash: hash,
                        context: "internal".into(),
                        rule_version: "test".into(),
                        episode: 0,
                        cumulative_active_ms: 0,
                        created_at_unix_ms: now,
                        expires_at_unix_ms: now + 60_000,
                        evidence_refs: vec!["private".into()],
                    },
                    now,
                )
                .unwrap();
            let status = read();
            assert_eq!(status["status"], "quarantined");
            assert_eq!(status["local_policy"]["mempool_verified"], true);
            assert!(!status.to_string().contains("private"));
            assert_eq!(pool.lock().verified_count(), 2);
        }
        pool.lock()
            .hold_transaction_until_expiry(&hash, "private note", 0, now)
            .unwrap();
        let held = read();
        assert_eq!(held["status"], "held");
        assert_eq!(held["local_policy"]["hold_expires_at_block"], 80);
        assert!(held["local_policy"]["mempool_verified"].is_null());
        #[cfg(feature = "admin")]
        assert_eq!(held["local_policy"]["quarantined"], true);
        assert!(!held.to_string().contains("private"));
        assert!(!held.to_string().contains("script"));
        assert_eq!(system.tx_firewall().operator_holds(now).len(), 1);
        assert_eq!(pool.lock().verified_count(), 1);
        assert_eq!(system.tracked_local_tx_count(), 2);
        let server = RpcServer::new(system.clone(), Default::default());
        let rpc = get_transaction_status(&server, &[json!(hash.to_string())]).unwrap();
        assert_eq!(rpc["status"], "not_found");
        assert!(rpc.get("local_policy").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rebroadcast_batches_cover_the_verified_set_once_per_round() {
        let (system, signed) = funded_rebroadcast_pool();
        let snapshot = system.try_read_snapshot().unwrap();
        let pool = system.mempool();
        let add = |nonce, expiry| track_verified(&system, &snapshot, signed(nonce, expiry));
        let urgent = add(1, 1);
        let mut tied = [add(2, 2), add(3, 2)];
        tied.sort_unstable_by_key(UInt256::as_bytes);
        system.track_local_transaction(urgent, 1);
        let queued = signed(4, 1);
        system.track_local_transaction(queued.hash(), queued.valid_until_block());
        assert!(pool.lock().insert_unverified(queued));
        assert_eq!(system.tracked_local_tx_count(), 4);

        let batch = |n| system.collect_pending_local_txs_for_rebroadcast(n);
        assert_eq!(batch(2), [urgent, tied[0]]);
        assert!(batch(0).is_empty());
        assert_eq!(batch(2), [tied[1]]);
        assert_eq!(batch(2), [urgent, tied[0]]);

        // Removing the previous boundary must not skip the next pending hash.
        pool.lock()
            .hold_transaction_until_expiry(&tied[0], "review", 0, 1)
            .unwrap();
        assert_eq!(batch(2), [tied[1]]);
        assert_eq!(batch(2), [urgent, tied[1]]);
        assert!(pool.lock().try_remove_verified_tx(&urgent));
        assert_eq!(batch(usize::MAX), [tied[1]]);
        assert_eq!(system.tracked_local_tx_count(), 4);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rebroadcast_257_verified_withdrawals_survive_a_changing_batch_boundary() {
        const BATCH: usize = 256;
        let (system, signed) = funded_rebroadcast_pool();
        let snapshot = system.try_read_snapshot().unwrap();
        let mut pending: Vec<_> = (1..=257)
            .map(|nonce| track_verified(&system, &snapshot, signed(nonce, 2)))
            .collect();
        pending.sort_unstable_by_key(UInt256::as_bytes);
        let boundary = pending[BATCH - 1];
        system.track_local_transaction(boundary, 2);
        assert_eq!(system.mempool().lock().verified_count(), 257);
        assert_eq!(system.tracked_local_tx_count(), 257);
        let batch = || system.collect_pending_local_txs_for_rebroadcast(BATCH);
        assert_eq!(batch(), &pending[..BATCH]);
        assert_eq!(batch(), [pending[BATCH]]);

        // Repeat the first page, then confirm its last transaction and add a
        // later expiry. A positional offset would now skip the 257th hash.
        assert_eq!(batch(), &pending[..BATCH]);
        assert!(system.mempool().lock().try_remove_verified_tx(&boundary));
        let late = track_verified(&system, &snapshot, signed(258, 3));
        drop(snapshot);
        let advance = |height| {
            let mut store = system.context().store_snapshot_cache();
            let ledger = LedgerContract::new();
            if height == 1 {
                let (key, item) = ledger
                    .encode_transaction_hash_only_entry(&boundary, height)
                    .unwrap();
                store.add(key, item);
            }
            ledger
                .set_current_block_state(store.data_cache(), &UInt256::zero(), height)
                .unwrap();
            store.try_commit().unwrap();
            system.ledger_context().record_tip(height);
        };
        advance(1);
        assert_eq!(batch(), [pending[BATCH], late]);
        assert!(!system.is_local_transaction_tracked(&boundary));
        pending.remove(BATCH - 1);
        assert_eq!(batch(), pending);

        // Even before pool maintenance, VUB == tip ends eligibility.
        advance(2);
        assert_eq!(batch(), [late]);
        assert_eq!(system.tracked_local_tx_count(), 1);
        advance(3);
        assert!(batch().is_empty());
        assert_eq!(system.tracked_local_tx_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn confirmed_status_uses_persisted_vm_state_without_application_logs() {
        use crate::test_support::build_signed_transaction;
        use neo_wallets::KeyPair;

        let system = crate::test_support::test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let key = KeyPair::from_private_key(&[7; 32]).unwrap();
        for state in [VmState::HALT, VmState::FAULT, VmState::NONE] {
            let tx =
                build_signed_transaction(system.settings(), &key, u32::from(state.to_byte()), 1000);
            let hash = tx.hash();
            let (k, v) = LedgerContract::new()
                .encode_transaction_entry(&tx, &hash, 1, state)
                .unwrap();
            let mut store = system.context().store_snapshot_cache();
            // Keep the transaction and no body, distinct from the empty genesis.
            LedgerContract::new()
                .set_current_block_state(store.data_cache(), &UInt256::from([1; 32]), 1)
                .unwrap();
            store.add(k, v);
            store.try_commit().unwrap();
            system.track_local_transaction(hash, tx.valid_until_block());
            #[cfg(feature = "mcp")]
            {
                let read = transaction_status(&system, hash, StatusView::Inspect).unwrap();
                assert_eq!(read["vmstate"], json!(state.final_name()));
                assert_eq!(read["tracked_for_rebroadcast"], false);
                assert!(system.is_local_transaction_tracked(&hash));
            }
            let status = get_transaction_status(&server, &[json!(hash.to_string())]).unwrap();
            assert_eq!(status["status"], "confirmed");
            assert_eq!(status["tracked_for_rebroadcast"], false);
            assert!(!system.is_local_transaction_tracked(&hash));
            assert_eq!(status["transaction_available"], true);
            assert_eq!(status["vmstate"], json!(state.final_name()));
            if state.is_final() {
                assert_eq!(status["execution_evidence"], "ledger_only");
            }
            assert!(status["exception"].is_null());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn compact_history_distinguishes_hash_only_reconstructed_and_later_transactions() {
        use neo_protocol::payloads::{Block, Signer, Witness, WitnessScope};
        use neo_storage::StorageItem;
        use neo_system::snapshot_history::SnapshotHistory;

        let system = crate::test_support::test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let ledger = LedgerContract::new();
        let mut store = system.context().store_snapshot_cache();
        let historical = UInt256::from([1; 32]);
        let (key, item) = ledger
            .encode_transaction_hash_only_entry(&historical, 1)
            .unwrap();
        store.add(key, item);
        let mut parent = UInt256::from([2; 32]);
        ledger.stage_block_hash_index(store.data_cache(), 1, &parent);
        let mut hashes = vec![historical];
        let mut anchor = UInt256::zero();
        for index in [2, 3] {
            let mut tx = Transaction::new();
            tx.set_nonce(index);
            tx.set_script(vec![0x40]);
            tx.set_signers(vec![Signer::new(
                UInt160::from([1; 20]),
                WitnessScope::NONE,
            )]);
            tx.set_witnesses(vec![Witness::empty()]);
            hashes.push(tx.hash());
            let mut block = Block::new();
            block.header.set_index(index);
            block.header.set_prev_hash(parent);
            block.transactions.push(tx);
            block.rebuild_merkle_root();
            ledger
                .stage_anchor_block_with_vm_states(
                    store.data_cache(),
                    &block,
                    &[VmState::HALT.to_byte()],
                )
                .unwrap();
            parent = block.hash();
            if index == 2 {
                anchor = parent;
            }
        }
        ledger
            .set_current_block_state(store.data_cache(), &parent, 3)
            .unwrap();
        store.try_commit().unwrap();
        let receipt =
            |hash: UInt256| get_transaction_receipt(&server, &[json!(hash.to_string())]).unwrap();
        let install = |history: &Value| {
            let mut cache = system.context().store_snapshot_cache();
            cache
                .try_update(
                    SnapshotHistory::key(),
                    StorageItem::from_bytes(serde_json::to_vec(history).unwrap()),
                )
                .unwrap();
            cache.try_commit().unwrap();
        };
        let mut history = json!({
            "version":3, "network":system.settings().network, "height":2,
            "block_hash":anchor.to_string(), "state_root":UInt256::from([3; 32]).to_string(),
            "ledger_from":2, "compact_through":2, "full_state":false
        });
        assert_eq!(
            receipt(hashes[1]).get("compact_history"),
            Some(&Value::Null)
        );
        install(&history);
        #[cfg(any(feature = "admin", feature = "mcp"))]
        let (_, _, batch) = inspect_transaction_statuses(&system, &hashes).unwrap();
        for (i, hash) in hashes.iter().enumerate() {
            let row = receipt(*hash);
            assert_eq!(row["compact_history"], i <= 1);
            assert_eq!(row["transaction_available"], i > 0);
            assert_eq!(
                row["witnesses_may_be_incomplete"],
                json!((i == 1).then_some(true))
            );
            assert_eq!(
                row["execution_evidence"],
                if i == 0 { "unknown" } else { "ledger_only" }
            );
            let status = get_transaction_status(&server, &[json!(hash.to_string())]).unwrap();
            for field in ["compact_history", "witnesses_may_be_incomplete"] {
                assert_eq!(row.get(field), status.get(field));
                #[cfg(any(feature = "admin", feature = "mcp"))]
                assert_eq!(row.get(field), batch[i].get(field));
            }
        }
        history["version"] = json!(4);
        install(&history);
        assert_eq!(receipt(hashes[1])["compact_history"], true);
        history["ledger_from"] = json!(1);
        history["compact_through"] = Value::Null;
        install(&history);
        assert_eq!(receipt(hashes[1])["compact_history"], false);
        history["block_hash"] = json!(parent.to_string());
        for invalid in [history, json!({})] {
            install(&invalid);
            let row = receipt(hashes[1]);
            assert!(
                row["compact_history"].is_null() && row["witnesses_may_be_incomplete"].is_null()
            );
            assert_eq!(row["vmstate"], "HALT");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn compact_confirmation_only_uses_matching_final_transaction_logs() {
        use neo_storage::persistence::with_exclusive_snapshot;
        let system = crate::test_support::test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let hash = UInt256::from([0x45; 32]);
        let (key, item) = LedgerContract::new()
            .encode_transaction_hash_only_entry(&hash, 1)
            .unwrap();
        let mut ledger = system.context().store_snapshot_cache();
        let tip = UInt256::from([1; 32]);
        let contract = LedgerContract::new();
        contract
            .set_current_block_state(ledger.data_cache(), &tip, 1)
            .unwrap();
        // A compact snapshot can retain an index without the block body.
        contract.stage_block_hash_index(ledger.data_cache(), 1, &tip);
        ledger.add(key, item);
        ledger.try_commit().unwrap();
        let logs_store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let logs = Arc::new(ApplicationLogsService::new(
            ApplicationLogsSettings::default(),
            logs_store.clone(),
        ));
        system
            .add_service::<ApplicationLogsService, _>(logs)
            .unwrap();
        let request = || get_transaction_status(&server, &[json!(hash.to_string())]);
        let write_log = |id: UInt256, executions: Value| {
            let log = json!({"txid":id.to_string(),"executions":executions});
            let mut key = vec![0x41];
            key.extend_from_slice(hash.as_byte_slice());
            with_exclusive_snapshot(&mut logs_store.snapshot(), "write log", |s| {
                s.put(key, serde_json::to_vec(&log).unwrap())
                    .map_err(|e| e.to_string())?;
                s.try_commit().map_err(|e| e.to_string())
            })
            .unwrap();
        };
        write_log(hash, json!([{"vmstate":"HALT"}]));
        let compact = request().unwrap();
        assert_eq!(compact["vmstate"], "HALT");
        assert_eq!(compact["blockhash"], tip.to_string());
        assert!(compact["blocktime"].is_null());

        // A missing body does not excuse a contradiction between two
        // persisted pointers at the same height.
        let set_tip = |hash: UInt256| {
            let mut store = system.context().store_snapshot_cache();
            contract
                .set_current_block_state(store.data_cache(), &hash, 1)
                .unwrap();
            store.try_commit().unwrap();
        };
        system.track_local_transaction(hash, 1000);
        set_tip(UInt256::from([2; 32]));
        assert!(request().is_err());
        #[cfg(feature = "mcp")]
        assert!(inspect_transaction_statuses(&system, &[hash]).is_err());
        assert!(system.is_local_transaction_tracked(&hash));
        set_tip(tip);
        for executions in [
            json!([{"vmstate":"BREAK"}]),
            json!([{"vmstate":"HALT"},{"vmstate":"FAULT"}]),
            json!([{"vmstate":"FAULT"},{"vmstate":"HALT"}]),
            json!([{"vmstate":"HALT","trigger":"Verification"}]),
            json!([{"vmstate":"HALT","trigger":null}]),
        ] {
            write_log(hash, executions.clone());
            let status = request().unwrap();
            assert_eq!(status["status"], "confirmed");
            assert!(status["vmstate"].is_null(), "{executions}");
            assert_eq!(status["execution_evidence"], "ambiguous_log");
        }
        system.track_local_transaction(hash, 1000);
        write_log(UInt256::zero(), json!([{"vmstate":"HALT"}]));
        assert!(request().is_err());
        assert!(system.is_local_transaction_tracked(&hash));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transfer_scans_reject_disagreement_with_persisted_execution() {
        use crate::test_support::build_signed_transaction;
        use neo_protocol::payloads::Block;
        use neo_wallets::KeyPair;

        let mut settings = ProtocolSettings::mainnet();
        settings.seed_list.clear();
        let fork = settings.hardforks[&Hardfork::HfHuyao];
        let system = crate::test_support::test_system_with(settings);
        let server = RpcServer::new(system.clone(), Default::default());
        let logs = Arc::new(ApplicationLogsService::new(
            ApplicationLogsSettings {
                network: system.settings().network,
                ..Default::default()
            },
            Arc::new(MemoryStore::new()),
        ));
        system
            .add_service::<ApplicationLogsService, _>(logs.clone())
            .unwrap();
        let ledger = LedgerContract::new();
        let key = KeyPair::from_private_key(&[7; 32]).unwrap();
        let mut previous = system.genesis_block().hash();
        for (height, persisted) in [
            (fork - 1, VmState::NONE),
            (fork, VmState::FAULT),
            (fork + 1, VmState::HALT),
        ] {
            let tx = build_signed_transaction(system.settings(), &key, height, 1000);
            let hash = tx.hash();
            let mut block = Block::new();
            block.header.set_prev_hash(previous);
            block.header.set_index(height);
            block.transactions = vec![tx];
            block.rebuild_merkle_root();
            let block_hash = block.hash();
            previous = block_hash;
            {
                let mut store = system.context().store_snapshot_cache();
                ledger
                    .stage_anchor_block_with_vm_states(
                        store.data_cache(),
                        &block,
                        &[persisted.to_byte()],
                    )
                    .unwrap();
                ledger
                    .set_current_block_state(store.data_cache(), &block_hash, height)
                    .unwrap();
                store.try_commit().unwrap();
            }
            // Leave a valid receipt at the previous height for the next page.
            // A receipt can be fetched before log indexing finishes. It
            // reads only committed data, leaving local registrations intact.
            let params = [json!(hash.to_string())];
            let receipt = || get_transaction_receipt(&server, &params);
            system.track_local_transaction(hash, height + 2);
            let early = receipt().unwrap();
            assert_eq!(early["vmstate"], json!(persisted.final_name()));
            assert_eq!(
                early["execution_evidence"],
                if persisted.is_final() {
                    "ledger_only"
                } else {
                    "unknown"
                }
            );
            assert!(system.is_local_transaction_tracked(&hash));

            let states = if persisted == VmState::FAULT {
                ["HALT", "FAULT"]
            } else {
                ["FAULT", "HALT"]
            };
            for logged in states {
                let transfer = json!({
                    "contract": GasToken::contract_hash().to_string(), "eventname":"Transfer",
                    "state":{"type":"Array","value":[
                        {"type":"ByteString","value":"AgICAgICAgICAgICAgICAgICAgI="},
                        {"type":"ByteString","value":"AQEBAQEBAQEBAQEBAQEBAQEBAQE="},
                        {"type":"Integer","value":"12345"}
                    ]}
                });
                let records = [
                    (
                        0x40,
                        block_hash,
                        json!({"blockhash":block_hash.to_string(),"executions":[]}),
                    ),
                    (
                        0x41,
                        hash,
                        json!({"txid":hash.to_string(),"executions":[{
                            "vmstate": logged, "trigger":"Application", "notifications":[transfer]
                        }]}),
                    ),
                ]
                .map(|(prefix, id, log)| {
                    let mut key = vec![prefix];
                    key.extend_from_slice(id.as_byte_slice());
                    (key, serde_json::to_vec(&log).unwrap())
                });
                logs.commit_external_batch(Vec::from(records), (height, block_hash))
                    .unwrap();
                let status = get_transaction_status(&server, &[json!(hash.to_string())]).unwrap();
                let expected = persisted.final_name().unwrap_or(logged);
                assert_eq!(status["vmstate"], expected);
                let evidence = if logged != expected {
                    "conflict"
                } else if persisted.is_final() {
                    "consistent"
                } else {
                    "log_only"
                };
                assert_eq!(status["execution_evidence"], evidence);
                let observed = receipt().unwrap();
                for field in [
                    "txid",
                    "current_height",
                    "blockhash",
                    "blockindex",
                    "blocktime",
                    "confirmations",
                    "transaction_available",
                    "status",
                    "vmstate",
                    "execution_evidence",
                    "state_root_validated",
                ] {
                    assert_eq!(observed.get(field), status.get(field), "{field}");
                }
                for field in [
                    "sender",
                    "tracked_for_rebroadcast",
                    "notifications",
                    "script",
                    "exception",
                    "stack",
                    "witnesses",
                ] {
                    assert!(observed.get(field).is_none(), "{field}");
                }
                let one = get_block_transfers(&server, &[json!(height)]);
                // A conflict at the end of a non-empty page must not return
                // an earlier prefix, including when the filter selects no assets.
                let range = get_block_transfers_range(&server, &[json!(fork - 1), json!(height)]);
                if logged != expected {
                    assert!(
                        one.is_err() && range.is_err(),
                        "height={height} ledger={expected} log={logged}"
                    );
                    let filtered = get_block_transfers_range(
                        &server,
                        &[json!(fork - 1), json!(height), json!({"assets":[]})],
                    );
                    assert!(filtered.is_err());
                    // Raw logs remain available for operator diagnosis.
                    assert!(get_block_application_logs(&server, &[json!(height)]).is_ok());
                } else {
                    let one = one.unwrap();
                    assert_eq!(
                        one["nep17_transfers"].as_array().unwrap().len(),
                        usize::from(logged == "HALT")
                    );
                    assert_eq!(
                        range.unwrap()["blocks"][height.saturating_sub(fork - 1) as usize]["nep17_transfers"],
                        one["nep17_transfers"]
                    );
                }
            }
            if height == fork + 1 {
                let request =
                    || get_transaction_status(&server, &[json!(hash.to_string())]).unwrap();
                let transfers = || get_block_transfers(&server, &[json!(height)]);
                // Full entries must contain a final decision after activation.
                let mut store = system.context().store_snapshot_cache();
                LedgerContract::update_transaction_vm_state_static(
                    store.data_cache(),
                    &hash,
                    VmState::NONE,
                )
                .unwrap();
                store.try_commit().unwrap();
                assert!(transfers().is_err());
                assert!(request()["vmstate"].is_null());
                assert_eq!(request()["execution_evidence"], "invalid_ledger");
                let invalid = receipt().unwrap();
                assert!(invalid["vmstate"].is_null());
                assert_eq!(invalid["execution_evidence"], "invalid_ledger");

                // Compact history must still agree on the inclusion height.
                let compact = |index| {
                    let mut store = system.context().store_snapshot_cache();
                    let (key, item) = ledger
                        .encode_transaction_hash_only_entry(&hash, index)
                        .unwrap();
                    store.try_update(key, item).unwrap();
                    store.try_commit().unwrap();
                };
                compact(height - 1);
                assert!(transfers().is_err());
                system.track_local_transaction(hash, height + 2);
                let misplaced = get_transaction_status(&server, &[json!(hash.to_string())]);
                assert!(misplaced.is_err(), "{misplaced:?}");
                assert!(receipt().is_err());
                #[cfg(feature = "mcp")]
                assert!(inspect_transaction_statuses(&system, &[UInt256::zero(), hash]).is_err());
                assert!(system.is_local_transaction_tracked(&hash));
                compact(height);
                assert_eq!(
                    transfers().unwrap()["nep17_transfers"][0]["amount"],
                    "12345"
                );
                let pruned = receipt().unwrap();
                assert_eq!(pruned["transaction_available"], false);
                assert_eq!(pruned["execution_evidence"], "log_only");
                assert!(system.is_local_transaction_tracked(&hash));
                assert_eq!(request()["execution_evidence"], "log_only");
                assert!(!system.is_local_transaction_tracked(&hash));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_does_not_retire_tracking_for_inconsistent_records() {
        use crate::test_support::build_signed_transaction;
        use neo_protocol::payloads::Block;
        use neo_wallets::KeyPair;

        let system = crate::test_support::test_system();
        let server = RpcServer::new(system.clone(), Default::default());
        let ledger = LedgerContract::new();
        let key = KeyPair::from_private_key(&[7; 32]).unwrap();
        let signed = |nonce| build_signed_transaction(system.settings(), &key, nonce, 1000);
        let tx = signed(15);
        let hash = tx.hash();
        let mut block = Block::new();
        block.header.set_index(2);
        block.transactions = vec![tx.clone()];
        block.rebuild_merkle_root();
        let block_hash = block.hash();
        let write = |tx: &Transaction, height, hashes: &[UInt256]| {
            let mut store = system.context().store_snapshot_cache();
            let (index, body) = ledger
                .encode_block_entries(&block.header, &block_hash, hashes)
                .unwrap();
            let record = ledger
                .encode_transaction_entry(tx, &hash, height, VmState::HALT)
                .unwrap();
            for (key, item) in [index, body, record] {
                store.try_update(key, item).unwrap();
            }
            ledger
                .set_current_block_state(store.data_cache(), &block_hash, 2)
                .unwrap();
            store.try_commit().unwrap();
        };
        let query = || get_transaction_status(&server, &[json!(hash.to_string())]);
        let wrong_tx = signed(16);
        // Even without a height index, the current hash can identify a
        // retained block. A different transaction cannot claim inclusion.
        {
            let mut store = system.context().store_snapshot_cache();
            let (key, item) = ledger
                .encode_trimmed_block_entry(&block.header, &block_hash, &[hash])
                .unwrap();
            store.add(key, item);
            let (key, item) = ledger
                .encode_transaction_entry(&wrong_tx, &wrong_tx.hash(), 2, VmState::HALT)
                .unwrap();
            store.add(key, item);
            ledger
                .set_current_block_state(store.data_cache(), &block_hash, 2)
                .unwrap();
            store.try_commit().unwrap();
        }
        system.track_local_transaction(wrong_tx.hash(), 1000);
        assert!(get_transaction_status(&server, &[json!(wrong_tx.hash().to_string())]).is_err());
        #[cfg(feature = "mcp")]
        assert!(inspect_transaction_statuses(&system, &[wrong_tx.hash()]).is_err());
        assert!(system.is_local_transaction_tracked(&wrong_tx.hash()));

        let mut rejected = Vec::new();
        for (entry, height, hashes) in [
            (&wrong_tx, 2, vec![hash]),
            (&tx, 2, vec![hash, wrong_tx.hash()]),
            (&tx, 2, vec![hash, hash]),
            (&tx, 3, vec![hash]),
        ] {
            write(entry, height, &hashes);
            system.track_local_transaction(hash, 1000);
            let status = query();
            rejected.push((status.is_err(), system.is_local_transaction_tracked(&hash)));
        }
        assert_eq!(rejected, [(true, true); 4]);
        // An invalid pre-Huyao state byte decodes to NONE in the legacy VM
        // projection. It must not be eligible for a successful log fallback.
        let (k, item) = ledger
            .encode_transaction_entry(&tx, &hash, 2, VmState::HALT)
            .unwrap();
        let mut bytes = item.value_bytes().to_vec();
        assert_eq!(bytes.last(), Some(&VmState::HALT.to_byte()));
        *bytes.last_mut().unwrap() = 3;
        let mut store = system.context().store_snapshot_cache();
        store
            .try_update(k, neo_storage::StorageItem::from_bytes(bytes))
            .unwrap();
        store.try_commit().unwrap();
        assert!(query().is_err());
        assert!(system.is_local_transaction_tracked(&hash));

        write(&tx, 2, &[hash]);
        assert_eq!(query().unwrap()["confirmations"], 1);
        assert!(!system.is_local_transaction_tracked(&hash));
    }

    #[test]
    fn a_pruned_transaction_body_keeps_the_trimmed_block_log_path() {
        let store = StoreCache::new_from_snapshot(MemoryStore::new().snapshot());
        let log = json!({"executions":[{"vmstate":"HALT","notifications":[]}]});
        check_transfer_execution(&store, &UInt256::zero(), 100, true, &log).unwrap();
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
    async fn transfer_confirmation_uses_the_exact_signed_root_even_with_gaps() {
        use neo_protocol::payloads::Witness;
        use neo_system::state_service::{
            StateRoot, commit_handlers::stage_validated_state_root_record,
        };

        let system = crate::test_support::test_system();
        let block = system.genesis_block();
        let logs = ApplicationLogsService::new(
            ApplicationLogsSettings {
                network: system.settings().network,
                ..ApplicationLogsSettings::default()
            },
            Arc::new(MemoryStore::new()),
        );
        logs.commit_external_batch(
            logs.encode_block_logs(&block, &[]).unwrap(),
            (0, block.hash()),
        )
        .unwrap();
        system
            .add_service::<ApplicationLogsService, _>(logs)
            .unwrap();
        let server = RpcServer::new(system.clone(), Default::default());
        let stage = |height| {
            let mut store = system.context().store_snapshot_cache();
            let mut root = StateRoot::new_current(height, UInt256::from([0x55; 32]));
            root.witness = Some(Witness::new_with_scripts(vec![1], vec![2]));
            stage_validated_state_root_record(&store, &root).unwrap();
            store.try_commit().unwrap();
        };
        let check = |signed| {
            let one = get_block_transfers(&server, &[json!(0)]).unwrap();
            let range = get_block_transfers_range(&server, &[json!(0), json!(0)]).unwrap();
            let logs = get_block_application_logs(&server, &[json!(0)]).unwrap();
            assert_eq!(range["state_root_validated_index"], 2);
            for row in [&one, &range["blocks"][0], &logs] {
                assert_eq!(row["previousblockhash"], UInt256::zero().to_string());
            }
            assert_eq!(
                range["blocks"][0]["state_root_validated"],
                one["state_root_validated"]
            );
            assert_eq!(logs["state_root_validated"], one["state_root_validated"]);
            assert_eq!(one["state_root_validated"] == true, signed);
        };
        stage(2);
        check(false);
        stage(0);
        check(true);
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
