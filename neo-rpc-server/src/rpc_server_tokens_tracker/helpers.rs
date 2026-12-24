use crate::rpc_error::RpcError;
use crate::rpc_helpers::{internal_error, invalid_params};
use crate::tokens_tracker::trackers::tracker_base::TokenTransferKeyView;
use crate::tokens_tracker::trackers::tracker_base::TrackerBase;
use crate::tokens_tracker::{
    Nep11BalanceKey, Nep11Tracker, Nep11TransferKey, Nep17BalanceKey, Nep17Tracker,
    Nep17TransferKey, TokenBalance, TokenTransfer, TokenTransferKey, TokensTrackerService,
    TokensTrackerSettings, find_prefix,
};
use neo_cryptography::Hex;
use neo_execution::application_engine::TEST_MODE_GAS;
use neo_execution::native::contract_management::ContractManagement;
use neo_primitives::CallFlags;
use neo_primitives::UInt160;
use neo_primitives::codec::Serializable;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_vm::VmState as VMState;
use neo_wallets::helper::Helper as WalletHelper;
use num_traits::ToPrimitive;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

use super::RpcServer;

pub(super) fn tracker_service(server: &RpcServer) -> Result<Arc<TokensTrackerService>, RpcError> {
    server
        .system()
        .get_service::<TokensTrackerService>()
        .map_err(|err| internal_error(err.to_string()))?
        .ok_or_else(RpcError::method_not_found)
}

pub(super) fn parse_address_param(
    params: &[Value],
    index: usize,
    method: &str,
    address_version: u8,
) -> Result<UInt160, RpcError> {
    let text = params
        .get(index)
        .and_then(|value| value.as_str())
        .ok_or_else(|| invalid_params(format!("{method} requires address parameter")))?;

    if text.len() < 40 {
        UInt160::from_address_with_version(text, address_version)
            .map_err(|_| invalid_params(format!("Invalid address: {text}")))
    } else {
        UInt160::parse(text).map_err(|_| invalid_params(format!("Invalid script hash: {text}")))
    }
}

pub(super) fn parse_optional_u64_field(value: Option<&Value>) -> Result<Option<u64>, RpcError> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Null => Ok(None),
        Value::Number(num) => num
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid_params("Expected unsigned integer")),
        Value::String(text) => text
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| invalid_params("Expected unsigned integer")),
        _ => Err(invalid_params("Expected unsigned integer")),
    }
}

pub(super) fn parse_token_id_param(
    params: &[Value],
    index: usize,
    method: &str,
) -> Result<Vec<u8>, RpcError> {
    let value = params
        .get(index)
        .ok_or_else(|| invalid_params(format!("{method} requires tokenId parameter")))?;
    match value {
        Value::String(text) => decode_token_id(text),
        Value::Number(num) => decode_token_id(&num.to_string()),
        _ => Err(invalid_params(format!(
            "{method} requires tokenId parameter"
        ))),
    }
}

fn decode_token_id(text: &str) -> Result<Vec<u8>, RpcError> {
    use base64::Engine as _;

    if let Some(hex_part) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return Hex::try_decode(hex_part).map_err(|_| invalid_params("Invalid tokenId"));
    }
    // Bare even-length hex first so NeoGo `GetBytesHex` hex strings (e.g. "0102",
    // "42") keep decoding identically instead of being consumed as base64.
    if (text.is_empty()
        || (text.len().is_multiple_of(2) && text.bytes().all(|b| b.is_ascii_hexdigit())))
        && let Ok(bytes) = Hex::try_decode(text)
    {
        return Ok(bytes);
    }
    for engine in [
        &base64::engine::general_purpose::STANDARD,
        &base64::engine::general_purpose::STANDARD_NO_PAD,
    ] {
        if let Ok(bytes) = engine.decode(text)
            && !bytes.is_empty()
        {
            return Ok(bytes);
        }
    }
    Ok(text.as_bytes().to_vec())
}

/// Newest-first transfers of one user recorded under `prefix`, at most
/// `max_results` of them, as RPC objects; `token_id` supplies the NEP-11
/// `tokenid` field of a key.
///
/// Mirrors C# v3.11.6 `TrackerBase.QueryTransfersDescending`: backward-seeks
/// timestamps in descending order, restoring ascending raw key order within
/// each complete timestamp, and when a boundary timestamp exceeds the
/// remaining `max_results`, retains the entries with the highest
/// `block_xfer_notification_index` (tie-broken by original seek order).
fn transfer_list<K>(
    store: &dyn neo_storage::persistence::Store,
    prefix: u8,
    script_hash: &UInt160,
    start: u64,
    end: u64,
    address_version: u8,
    max_results: usize,
    token_id: impl Fn(&K) -> Option<String>,
) -> Result<Value, RpcError>
where
    K: Serializable + AsRef<TokenTransferKey>,
{
    if start > end || max_results == 0 {
        return Ok(Value::Array(Vec::new()));
    }

    let mut prefix_bytes = Vec::with_capacity(1 + UInt160::LENGTH);
    prefix_bytes.push(prefix);
    prefix_bytes.extend_from_slice(script_hash.as_byte_slice());

    let start_key = [prefix_bytes.as_slice(), &start.to_be_bytes()].concat();
    let end_key = [prefix_bytes.as_slice(), &end.to_be_bytes()].concat();

    let common_len = start_key
        .iter()
        .zip(end_key.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let scan_prefix = start_key[..common_len].to_vec();
    let max_scan = crate::tokens_tracker::extensions::scan_limit(max_results);

    struct HeapItem<K> {
        notif_idx: u32,
        order: i64,
        key: K,
        value_bytes: Vec<u8>,
    }
    impl<K> PartialEq for HeapItem<K> {
        fn eq(&self, other: &Self) -> bool {
            (self.notif_idx, self.order) == (other.notif_idx, other.order)
        }
    }
    impl<K> Eq for HeapItem<K> {}
    impl<K> PartialOrd for HeapItem<K> {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl<K> Ord for HeapItem<K> {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            // Min-heap via Reverse-style ordering: smallest (notif_idx, order) pops first.
            (other.notif_idx, other.order).cmp(&(self.notif_idx, self.order))
        }
    }

    let snapshot = store.snapshot();
    let mut remaining = max_results;
    let mut output: Vec<(K, TokenTransfer)> = Vec::with_capacity(max_results.min(64));
    let mut same_timestamp: Vec<(K, Vec<u8>)> = Vec::new();
    let mut latest: Option<std::collections::BinaryHeap<HeapItem<K>>> = None;
    let mut current_ts: Option<u64> = None;
    let mut order: i64 = 0;

    for (scanned, (key_bytes, value_bytes)) in snapshot
        .find_backward_from(Some(&scan_prefix), &end_key)
        .enumerate()
    {
        if scanned >= max_scan || key_bytes.as_slice() < start_key.as_slice() {
            break;
        }
        if !key_bytes.starts_with(&end_key) && key_bytes.as_slice() > end_key.as_slice() {
            continue;
        }
        if key_bytes.len() <= 1 {
            continue;
        }
        let mut key_reader = neo_primitives::codec::MemoryReader::new(&key_bytes[1..]);
        let key = K::deserialize(&mut key_reader)
            .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;
        let ts = key.timestamp_ms();

        if current_ts != Some(ts) {
            if latest.is_some() || same_timestamp.len() == remaining {
                break;
            }
            for (k, v_bytes) in same_timestamp.drain(..).rev() {
                let mut val_reader = neo_primitives::codec::MemoryReader::new(&v_bytes);
                let val = TokenTransfer::deserialize(&mut val_reader)
                    .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;
                output.push((k, val));
            }
            remaining = max_results.saturating_sub(output.len());
            if remaining == 0 {
                break;
            }
            current_ts = Some(ts);
        }

        if latest.is_none() {
            if same_timestamp.len() < remaining {
                same_timestamp.push((key, value_bytes));
                continue;
            }
            let mut heap = std::collections::BinaryHeap::with_capacity(remaining + 1);
            for (i, (k, v_bytes)) in same_timestamp.drain(..).enumerate() {
                let notif_idx = k.block_xfer_notification_index();
                heap.push(HeapItem {
                    notif_idx,
                    order: -(i as i64),
                    key: k,
                    value_bytes: v_bytes,
                });
            }
            order = -(remaining as i64);
            latest = Some(heap);
        }

        if let Some(heap) = latest.as_mut() {
            let notif_idx = key.block_xfer_notification_index();
            let item_order = order;
            order -= 1;
            heap.push(HeapItem {
                notif_idx,
                order: item_order,
                key,
                value_bytes,
            });
            let _ = heap.pop();
        }
    }

    if let Some(heap) = latest {
        let mut items: Vec<HeapItem<K>> = heap.into_vec();
        items.sort_by_key(|item| item.order);
        for item in items {
            let mut val_reader = neo_primitives::codec::MemoryReader::new(&item.value_bytes);
            let val = TokenTransfer::deserialize(&mut val_reader)
                .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;
            output.push((item.key, val));
        }
    } else {
        for (k, v_bytes) in same_timestamp.into_iter().rev() {
            let mut val_reader = neo_primitives::codec::MemoryReader::new(&v_bytes);
            let val = TokenTransfer::deserialize(&mut val_reader)
                .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;
            output.push((k, val));
        }
    }

    Ok(Value::Array(
        output
            .into_iter()
            .map(|(key, value)| {
                let mut entry = transfer_entry(&key, &value, address_version);
                if let Some(token_id) = token_id(&key) {
                    entry.insert("tokenid".to_string(), Value::String(token_id));
                }
                Value::Object(entry)
            })
            .collect(),
    ))
}

/// RPC fields shared by NEP-17 and NEP-11 transfers.
fn transfer_entry(
    key: &impl TokenTransferKeyView,
    value: &TokenTransfer,
    address_version: u8,
) -> serde_json::Map<String, Value> {
    let transfer_address = if value.user_script_hash == UInt160::zero() {
        Value::Null
    } else {
        Value::String(WalletHelper::to_address(
            &value.user_script_hash,
            address_version,
        ))
    };
    serde_json::Map::from_iter([
        ("timestamp".to_string(), json!(key.timestamp_ms())),
        (
            "assethash".to_string(),
            Value::String(key.asset_script_hash().to_string()),
        ),
        ("transferaddress".to_string(), transfer_address),
        (
            "amount".to_string(),
            Value::String(value.amount.to_string()),
        ),
        ("blockindex".to_string(), json!(value.block_index)),
        (
            "transfernotifyindex".to_string(),
            json!(key.block_xfer_notification_index()),
        ),
        (
            "txhash".to_string(),
            Value::String(value.tx_hash.to_string()),
        ),
    ])
}

/// Reads one direction (sent or received) of the NEP-11 transfer history.
pub(super) fn collect_nep11_transfers(
    store: &dyn neo_storage::persistence::Store,
    prefix: u8,
    script_hash: &UInt160,
    start: u64,
    end: u64,
    address_version: u8,
    max_results: usize,
) -> Result<Value, RpcError> {
    transfer_list::<Nep11TransferKey>(
        store,
        prefix,
        script_hash,
        start,
        end,
        address_version,
        max_results,
        |key| Some(Hex::encode(&key.token)),
    )
}

/// Reads one direction (sent or received) of the NEP-17 transfer history.
pub(super) fn collect_nep17_transfers(
    store: &dyn neo_storage::persistence::Store,
    prefix: u8,
    script_hash: &UInt160,
    start: u64,
    end: u64,
    address_version: u8,
    max_results: usize,
) -> Result<Value, RpcError> {
    transfer_list::<Nep17TransferKey>(
        store,
        prefix,
        script_hash,
        start,
        end,
        address_version,
        max_results,
        |_| None,
    )
}

/// What the NEP-11 and NEP-17 RPC method families differ in.
#[derive(Clone, Copy)]
pub(super) struct TokenStandard {
    /// RPC method family: `getnep11` or `getnep17`.
    pub family: &'static str,
    /// Whether the tracker of this standard is enabled.
    pub enabled: fn(&TokensTrackerSettings) -> bool,
    /// Balance, sent and received database prefixes of the standard.
    pub prefixes: fn() -> (u8, u8, u8),
    /// Reads one direction (sent or received) of the transfer history.
    pub transfers: fn(
        &dyn neo_storage::persistence::Store,
        u8,
        &UInt160,
        u64,
        u64,
        u8,
        usize,
    ) -> Result<Value, RpcError>,
}

pub(super) const NEP_11: TokenStandard = TokenStandard {
    family: "getnep11",
    enabled: TokensTrackerSettings::enabled_nep11,
    prefixes: Nep11Tracker::rpc_prefixes,
    transfers: collect_nep11_transfers,
};

pub(super) const NEP_17: TokenStandard = TokenStandard {
    family: "getnep17",
    enabled: TokensTrackerSettings::enabled_nep17,
    prefixes: Nep17Tracker::rpc_prefixes,
    transfers: collect_nep17_transfers,
};

/// Balance key of a token standard as read by the `getnep*balances` methods.
pub(super) trait BalanceKey: Serializable {
    /// Asset the balance belongs to.
    fn asset(&self) -> UInt160;
    /// Token id of an NEP-11 balance.
    fn token_id(&self) -> Option<String>;
}

impl BalanceKey for Nep11BalanceKey {
    fn asset(&self) -> UInt160 {
        self.asset_script_hash
    }

    fn token_id(&self) -> Option<String> {
        Some(Hex::encode(&self.token))
    }
}

impl BalanceKey for Nep17BalanceKey {
    fn asset(&self) -> UInt160 {
        self.asset_script_hash
    }

    fn token_id(&self) -> Option<String> {
        None
    }
}

/// Balance rows stored for one asset of an account.
pub(super) struct AssetBalances {
    /// `assethash`, `name`, `symbol` and `decimals` of the asset.
    pub head: Map<String, Value>,
    /// Balance entries: `amount`, `lastupdatedblock` and, for NEP-11, `tokenid`.
    pub entries: Vec<Map<String, Value>>,
}

/// `assethash`, `name`, `symbol` and `decimals` of a tracked asset, or `None`
/// when it is not a deployed contract or does not answer `symbol`/`decimals`.
fn asset_head(
    snapshot: &neo_storage::persistence::PersistenceDataCache,
    settings: &neo_protocol::ProtocolSettings,
    asset: &UInt160,
    remaining_vm_gas: &mut i64,
) -> Result<Option<Map<String, Value>>, RpcError> {
    if *remaining_vm_gas <= 0 {
        return Ok(None);
    }
    let Some(contract) = ContractManagement::get_contract_from_snapshot(snapshot, asset)
        .map_err(|err| internal_error(err.to_string()))?
    else {
        return Ok(None);
    };
    let Some((symbol, decimals)) =
        query_asset_metadata_budgeted(snapshot, settings, asset, remaining_vm_gas)
    else {
        return Ok(None);
    };

    Ok(Some(Map::from_iter([
        ("assethash".to_string(), Value::String(asset.to_string())),
        ("name".to_string(), json!(contract.manifest.name)),
        ("symbol".to_string(), Value::String(symbol)),
        ("decimals".to_string(), Value::String(decimals.to_string())),
    ])))
}

/// The balances stored for the requested account, grouped by asset. The scan is
/// bounded by the configured `max_results`.
pub(super) fn asset_balances<K: BalanceKey>(
    server: &RpcServer,
    params: &[Value],
    standard: TokenStandard,
) -> Result<(UInt160, Vec<AssetBalances>), RpcError> {
    let service = tracker_service(server)?;
    if !(standard.enabled)(service.settings()) {
        return Err(RpcError::method_not_found());
    }

    let address_version = server.system().settings().address_version;
    let script_hash = parse_address_param(
        params,
        0,
        &format!("{}balances", standard.family),
        address_version,
    )?;
    let max_results = service.settings().max_results as usize;

    // R-6: bound the scan itself - the contract/metadata lookups below drop
    // rows, so the raw read must never be unbounded.
    let (balance_prefix, _, _) = (standard.prefixes)();
    let mut prefix = Vec::with_capacity(1 + UInt160::LENGTH);
    prefix.push(balance_prefix);
    prefix.extend_from_slice(script_hash.as_byte_slice());
    let balances = find_prefix::<K, TokenBalance>(service.store().as_ref(), &prefix, max_results)?;

    let store_cache = server.system().store_cache();
    let snapshot = Arc::new(store_cache.data_cache().clone());
    let system = server.system();
    let settings = system.settings();
    let mut assets: BTreeMap<Vec<u8>, AssetBalances> = BTreeMap::new();
    // Cap aggregate VM GAS spent across distinct asset metadata invocations in one RPC call
    // so spamming 1,000 malicious 50-GAS tokens cannot amplify into 50,000 GAS of execution.
    let mut remaining_vm_gas: i64 = TEST_MODE_GAS.saturating_mul(10);
    for (key, value) in balances {
        let mut entry = Map::from_iter([
            (
                "amount".to_string(),
                Value::String(value.balance.to_string()),
            ),
            (
                "lastupdatedblock".to_string(),
                json!(value.last_updated_block),
            ),
        ]);
        if let Some(token_id) = key.token_id() {
            entry.insert("tokenid".to_string(), Value::String(token_id));
        }

        match assets.entry(key.asset().to_bytes()) {
            Entry::Occupied(row) => row.into_mut(),
            Entry::Vacant(row) => {
                let Some(head) =
                    asset_head(&snapshot, settings, &key.asset(), &mut remaining_vm_gas)?
                else {
                    continue;
                };
                row.insert(AssetBalances {
                    head,
                    entries: Vec::new(),
                })
            }
        }
        .entries
        .push(entry);
    }

    Ok((script_hash, assets.into_values().collect()))
}

#[cfg(test)]
pub(super) fn query_asset_metadata(
    snapshot: &neo_storage::persistence::PersistenceDataCache,
    settings: &neo_protocol::ProtocolSettings,
    asset: &UInt160,
) -> Option<(String, u32)> {
    let mut budget = TEST_MODE_GAS;
    query_asset_metadata_budgeted(snapshot, settings, asset, &mut budget)
}

pub(super) fn query_asset_metadata_budgeted(
    snapshot: &neo_storage::persistence::PersistenceDataCache,
    settings: &neo_protocol::ProtocolSettings,
    asset: &UInt160,
    remaining_vm_gas: &mut i64,
) -> Option<(String, u32)> {
    let per_call_gas = (*remaining_vm_gas).clamp(0, TEST_MODE_GAS);
    if per_call_gas <= 0 {
        return None;
    }
    let mut script = ScriptBuilder::new();
    emit_contract_call(&mut script, asset, "decimals").ok()?;
    emit_contract_call(&mut script, asset, "symbol").ok()?;

    let engine = TrackerBase::run_script(
        snapshot,
        None,
        settings,
        per_call_gas,
        &script.to_array(),
        None,
    )
    .ok()?;
    *remaining_vm_gas = remaining_vm_gas.saturating_sub(engine.fee_consumed().max(0));
    if engine.state() != VMState::HALT {
        return None;
    }

    let result_stack = engine.result_stack();
    let symbol_item = result_stack.peek(0).ok()?;
    let decimals_item = result_stack.peek(1).ok()?;

    let symbol_bytes = symbol_item.as_bytes().ok()?;
    let symbol = String::from_utf8(symbol_bytes).ok()?;
    let decimals = decimals_item.as_integer().ok()?.to_u32()?;

    Some((symbol, decimals))
}

pub(super) fn emit_contract_call(
    builder: &mut ScriptBuilder,
    contract: &UInt160,
    method: &str,
) -> Result<(), RpcError> {
    builder.emit_opcode(OpCode::PUSH0);
    builder.emit_opcode(OpCode::NEWARRAY);
    crate::rpc_helpers::emit_contract_invocation(builder, contract, method, CallFlags::ALL)
}

pub(super) fn emit_contract_call_with_arg(
    builder: &mut ScriptBuilder,
    contract: &UInt160,
    method: &str,
    call_flags: CallFlags,
    arg: &[u8],
) -> Result<(), RpcError> {
    builder.emit_push_byte_array(arg);
    builder.emit_push_int(1);
    builder.emit_opcode(OpCode::PACK);
    crate::rpc_helpers::emit_contract_invocation(builder, contract, method, call_flags)
}

#[cfg(test)]
mod token_id_tests {
    use super::parse_token_id_param;
    use serde_json::json;

    #[test]
    fn parses_hex_base64_utf8_and_numbers() {
        assert_eq!(
            parse_token_id_param(&[json!("0x0102")], 0, "m").unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            parse_token_id_param(&[json!("0102")], 0, "m").unwrap(),
            vec![1, 2]
        );
        // "42" is bare hex (NeoGo GetBytesHex compatibility), not decimal 42.
        assert_eq!(
            parse_token_id_param(&[json!("42")], 0, "m").unwrap(),
            vec![0x42]
        );
        assert_eq!(
            parse_token_id_param(&[json!("AQI=")], 0, "m").unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            parse_token_id_param(&[json!("AQI")], 0, "m").unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            parse_token_id_param(&[json!("#token-1")], 0, "m").unwrap(),
            b"#token-1".to_vec()
        );
        assert_eq!(
            parse_token_id_param(&[json!(42)], 0, "m").unwrap(),
            vec![0x42]
        );
        assert_eq!(
            parse_token_id_param(&[json!("")], 0, "m").unwrap(),
            Vec::<u8>::new()
        );
        assert!(parse_token_id_param(&[json!("0xZZ")], 0, "m").is_err());
        assert!(parse_token_id_param(&[], 0, "m").is_err());
    }
}
