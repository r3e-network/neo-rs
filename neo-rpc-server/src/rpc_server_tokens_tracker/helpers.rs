use crate::rpc_error::RpcError;
use crate::rpc_helpers::{
    address_hash, internal_error, invalid_params, invalid_read_text, invalid_read_value,
    read_integer, required_read_address,
};
use crate::tokens_tracker::Nep17BalanceGap;
use crate::tokens_tracker::service::NcspBalanceSeed;
use crate::tokens_tracker::trackers::token_balance::MAX_AMOUNT_BYTES;
use crate::tokens_tracker::trackers::tracker_base::TokenTransferKeyView;
use crate::tokens_tracker::trackers::tracker_base::{BalanceContext, TrackerBase};
use crate::tokens_tracker::{
    Nep11BalanceKey, Nep11Tracker, Nep11TransferKey, Nep17BalanceKey, Nep17Tracker,
    Nep17TransferKey, TokenBalance, TokenTransfer, TokenTransferKey, TokensTrackerService,
    TokensTrackerSettings,
};
use neo_cryptography::Hex;
use neo_execution::application_engine::TEST_MODE_GAS;
use neo_execution::contract_state::ContractState;
use neo_execution::native::contract_management::{ContractManagement, PREFIX_CONTRACT};
use neo_execution::native::{GasToken, NeoToken};
use neo_primitives::CallFlags;
use neo_primitives::UInt160;
use neo_primitives::codec::json::MAX_SAFE_INTEGER;
use neo_primitives::codec::{MemoryReader, Serializable};
use neo_primitives::constants::MAX_STORAGE_VALUE_SIZE;
use neo_storage::StorageKey;
use neo_storage::persistence::{PersistenceDataCache, SeekDirection, StoreSnapshot};
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_vm::StackItem;
use neo_vm::VmState as VMState;
use neo_wallets::helper::Helper as WalletHelper;
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use parking_lot::RwLock;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

use super::RpcServer;

/// Decoded native token deployment (`NEO` or `GAS`) verified against complete
/// stored deployment bytes on every balance query.
pub(crate) struct CachedNativeDeployment {
    bytes: Box<[u8]>,
    contract: Arc<ContractState>,
}

/// Per-server two-slot byte-verified deployment cache (`[NEO, GAS]`).
pub(crate) type NativeTokenDeploymentCache = [RwLock<Option<Arc<CachedNativeDeployment>>>; 2];

#[inline]
fn native_deployment_slot(asset: &UInt160) -> Option<(usize, i32)> {
    if *asset == NeoToken::contract_hash() {
        Some((0, NeoToken::ID))
    } else if *asset == GasToken::contract_hash() {
        Some((1, GasToken::ID))
    } else {
        None
    }
}

pub(super) fn tracker_service(server: &RpcServer) -> Result<Arc<TokensTrackerService>, RpcError> {
    server
        .system()
        .get_service::<TokensTrackerService>()
        .map_err(|err| internal_error(err.to_string()))?
        .ok_or_else(RpcError::method_not_found)
}

pub(super) fn parse_address_param(params: &[Value], version: u8) -> Result<UInt160, RpcError> {
    required_read_address(params, 0, "address", version)
}

/// Preserve the extension's original parameter errors for short inputs.
pub(super) fn extended_property_address(
    params: &[Value],
    version: u8,
) -> Result<UInt160, RpcError> {
    let text = params
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params("getnep11properties requires address parameter"))?;
    address_hash(text, version).map_err(|label| invalid_read_text(label, text))
}

/// ParameterConverter binds UInt64 via double, restricting integers to the
/// safe range. A missing, null or zero timestamp selects the tracker default.
pub(super) fn transfer_time(value: Option<&Value>) -> Result<u64, RpcError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(0);
    };
    read_integer(value, 0.0..=MAX_SAFE_INTEGER as f64)
        .map(|n| n as u64)
        .ok_or_else(|| invalid_read_value("Invalid System.UInt64 value", value))
}

/// v3.11.6 ParameterConverter converts tokenId to text before HexToBytes.
pub(super) fn parse_nep11_properties_params(
    params: &[Value],
    address_version: u8,
) -> Result<(UInt160, Vec<u8>), RpcError> {
    let address = parse_address_param(params, address_version)?;
    let invalid = || invalid_params("Invalid token ID");
    let decimal;
    let text = match params.get(1) {
        None | Some(Value::Null) => {
            return Err(invalid_params("Required parameter 'tokenId' is missing"));
        }
        Some(Value::String(text)) => text,
        Some(Value::Number(number)) => {
            // Preserve exact JSON integers. Converting them through double would
            // silently select a different token above 2^53. Float inputs at
            // that boundary are already ambiguous in serde_json::Value.
            let value = number
                .as_u64()
                .or_else(|| {
                    let value = number.as_f64()?;
                    if value.fract() != 0.0 || value >= 9_007_199_254_740_992.0 {
                        return None;
                    }
                    value.to_u64()
                })
                .ok_or_else(invalid)?;
            // A longer invariant double representation has 17 digits (odd)
            // or a signed exponent, neither of which is a valid hex token.
            if value >= 10_000_000_000_000_000 {
                return Err(invalid());
            }
            decimal = value.to_string();
            &decimal
        }
        _ => return Err(invalid()),
    };
    Ok((address, Hex::try_decode(text).map_err(|_| invalid())?))
}

/// Preserve non-hex token IDs only on the Rust-specific extended method.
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

const TRANSFER_TIME_OFFSET: usize = 1 + UInt160::LENGTH;
const TRANSFER_TIME_END: usize = TRANSFER_TIME_OFFSET + size_of::<u64>();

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
    snapshot: &dyn StoreSnapshot,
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

    let mut start_key = [0u8; TRANSFER_TIME_END];
    start_key[0] = prefix;
    start_key[1..TRANSFER_TIME_OFFSET].copy_from_slice(script_hash.as_byte_slice());
    start_key[TRANSFER_TIME_OFFSET..].copy_from_slice(&start.to_be_bytes());
    let mut end_key = start_key;
    end_key[TRANSFER_TIME_OFFSET..].copy_from_slice(&end.to_be_bytes());
    let common_len = start_key
        .iter()
        .zip(end_key.iter())
        .take_while(|(left, right)| left == right)
        .count();
    // The end timestamp is inclusive. Seek strictly below its prefix
    // successor, carrying into the account prefix for u64::MAX.
    let upper = end_key.iter().rposition(|&b| b != u8::MAX).map(|i| {
        let mut next = end_key[..=i].to_vec();
        next[i] += 1;
        next
    });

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

    let mut rows = tracker_rows(
        snapshot,
        &start_key[..common_len],
        SeekDirection::Backward,
        upper,
        max_results,
    )
    .peekable();
    if rows
        .peek()
        .is_none_or(|(key, _)| key.as_slice() < start_key.as_slice())
    {
        return Ok(Value::Array(Vec::new()));
    }

    let mut remaining = max_results;
    // Reserve only for rows already buffered in the first page.
    let mut output: Vec<(K, TokenTransfer)> =
        Vec::with_capacity(max_results.min(rows.size_hint().0));
    let mut same_timestamp: Vec<(K, Vec<u8>)> = Vec::new();
    let mut latest: Option<std::collections::BinaryHeap<HeapItem<K>>> = None;
    let mut current_ts: Option<u64> = None;
    let mut order: i64 = 0;

    for (key_bytes, value_bytes) in rows {
        if key_bytes.as_slice() < start_key.as_slice() {
            break;
        }
        let mut key_reader = MemoryReader::new(&key_bytes[1..]);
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
            let items = std::mem::take(&mut same_timestamp);
            latest = Some(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(i, (key, value_bytes))| HeapItem {
                        notif_idx: key.block_xfer_notification_index(),
                        order: -(i as i64),
                        key,
                        value_bytes,
                    })
                    .collect(),
            );
            order = -(remaining as i64);
        }

        if let Some(heap) = latest.as_mut() {
            let notif_idx = key.block_xfer_notification_index();
            // Equal indices favor the earlier seek result. Replace only the
            // smallest entry when this row can actually displace it.
            if let Some(mut smallest) = heap.peek_mut()
                && notif_idx > smallest.notif_idx
            {
                *smallest = HeapItem {
                    notif_idx,
                    order,
                    key,
                    value_bytes,
                };
            }
            order -= 1;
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
    snapshot: &dyn StoreSnapshot,
    prefix: u8,
    script_hash: &UInt160,
    start: u64,
    end: u64,
    address_version: u8,
    max_results: usize,
) -> Result<Value, RpcError> {
    transfer_list::<Nep11TransferKey>(
        snapshot,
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
    snapshot: &dyn StoreSnapshot,
    prefix: u8,
    script_hash: &UInt160,
    start: u64,
    end: u64,
    address_version: u8,
    max_results: usize,
) -> Result<Value, RpcError> {
    transfer_list::<Nep17TransferKey>(
        snapshot,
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
    pub transfers:
        fn(&dyn StoreSnapshot, u8, &UInt160, u64, u64, u8, usize) -> Result<Value, RpcError>,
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
    /// NEP-11 applies the limit to tokens before collecting asset metadata.
    const COUNT_TOKENS: bool;
    /// Asset the balance belongs to.
    fn asset(&self) -> UInt160;
    /// Token id of an NEP-11 balance.
    fn token_id(&self) -> Option<String>;
}

impl BalanceKey for Nep11BalanceKey {
    const COUNT_TOKENS: bool = true;

    fn asset(&self) -> UInt160 {
        self.asset_script_hash
    }

    fn token_id(&self) -> Option<String> {
        Some(Hex::encode(&self.token))
    }
}

impl BalanceKey for Nep17BalanceKey {
    const COUNT_TOKENS: bool = false;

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

/// Page within one account's snapshot. Only the balance caller can tell which
/// rows count toward its limit. Transfers must finish their boundary timestamp.
fn tracker_rows<'a>(
    snapshot: &'a dyn StoreSnapshot,
    prefix: &'a [u8],
    direction: SeekDirection,
    mut cursor: Option<Vec<u8>>,
    max_results: usize,
) -> impl Iterator<Item = (Vec<u8>, Vec<u8>)> + 'a {
    const MAX_PAGE: usize = 64;
    let initial_page = match direction {
        SeekDirection::Forward => max_results,
        SeekDirection::Backward => max_results.saturating_add(1),
    }
    .min(MAX_PAGE);
    let mut remaining = max_results;
    let mut page_size = initial_page;
    std::iter::from_fn(move || {
        if page_size == 0 {
            return None;
        }
        // A full transfer result can only be displaced by another key from
        // its boundary timestamp. The cursor remains strictly exclusive.
        let scope = if direction == SeekDirection::Backward && remaining == 0 {
            cursor.as_deref()?.get(..TRANSFER_TIME_END)?
        } else {
            prefix
        };
        let page =
            snapshot.seek_limited_bytes(Some(scope), cursor.as_deref(), direction, page_size);
        remaining = remaining.saturating_sub(page.len());
        page_size = if page.len() < page_size {
            0
        } else if direction == SeekDirection::Backward && remaining > 0 {
            remaining.saturating_add(1).min(MAX_PAGE)
        } else {
            // Grow past skipped balances or a transfer tie. A short transfer
            // lookahead page should not reset the width of a large scan.
            (page_size * 2).max(initial_page).min(MAX_PAGE)
        };
        if page_size != 0 {
            cursor = page.last().map(|(key, _)| key.clone());
        }
        Some(page)
    })
    .flatten()
}

enum BalanceDeployment {
    Owned(ContractState),
    Shared(Arc<ContractState>),
}

impl BalanceDeployment {
    fn contract(&self) -> &ContractState {
        match self {
            Self::Owned(contract) => contract,
            Self::Shared(contract) => contract,
        }
    }
}

#[cfg(test)]
pub(super) fn asset_row(
    context: &BalanceContext<'_>,
    settings: &neo_protocol::ProtocolSettings,
    asset: &UInt160,
    contract: ContractState,
    remaining_vm_gas: &mut i64,
) -> Option<AssetBalances> {
    let head = asset_head_deployment(
        context,
        settings,
        asset,
        BalanceDeployment::Owned(contract),
        remaining_vm_gas,
        std::time::Instant::now() + TrackerBase::rpc_vm_timeout(),
    )
    .ok()?;
    Some(asset_balances_from_parts(
        asset,
        head.name.clone(),
        head.symbol.clone(),
        head.decimals.clone(),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MetadataFailure {
    Unavailable,
    TimedOut,
}

type AssetHeadResult = Result<Arc<CachedAssetHead>, MetadataFailure>;

/// A hash mismatch in a native asset's stored deployment is not a valid
/// balance row. A standalone metadata call can still reload its own record.
fn indexed_asset_head(
    context: &BalanceContext<'_>,
    settings: &neo_protocol::ProtocolSettings,
    asset: &UInt160,
    deployment: BalanceDeployment,
    remaining_vm_gas: &mut i64,
    deadline: std::time::Instant,
) -> AssetHeadResult {
    if deployment.contract().hash != *asset && native_deployment_slot(asset).is_some() {
        return Err(MetadataFailure::Unavailable);
    }
    asset_head_deployment(
        context,
        settings,
        asset,
        deployment,
        remaining_vm_gas,
        deadline,
    )
}

fn asset_head_deployment(
    context: &BalanceContext<'_>,
    settings: &neo_protocol::ProtocolSettings,
    asset: &UInt160,
    deployment: BalanceDeployment,
    remaining_vm_gas: &mut i64,
    deadline: std::time::Instant,
) -> AssetHeadResult {
    use MetadataFailure::{TimedOut, Unavailable};
    let per_asset_timeout = TrackerBase::rpc_vm_timeout();
    let remaining_timeout = deadline
        .saturating_duration_since(std::time::Instant::now())
        .min(per_asset_timeout);
    if remaining_timeout.is_zero() {
        return Err(TimedOut);
    }
    let token_id = if *asset == GasToken::contract_hash() {
        Some(GasToken::ID)
    } else if *asset == NeoToken::contract_hash() {
        Some(NeoToken::ID)
    } else {
        None
    };
    let contract = deployment.contract();
    let abi = &contract.manifest.abi;
    // The normal native ABI is ordered decimals before symbol. Resolve the
    // actual syscall only for conflicting offsets or a non-native stored ID.
    let by_offset = token_id.is_some()
        && contract.hash == *asset
        && (contract.id >= 0
            || matches!(
                (abi.get_method_ref("decimals", 0), abi.get_method_ref("symbol", 0)),
                (Some(d), Some(s)) if d.offset >= s.offset
            ));
    let (name, (symbol, decimals)) = if by_offset {
        let gas = (*remaining_vm_gas).clamp(0, TEST_MODE_GAS);
        if gas == 0 {
            return Err(Unavailable);
        }
        let outcome =
            neo_execution::application_engine::contract::run_rpc_native_token_metadata_with_status(
                context.snapshot,
                context.block(settings).ok_or(Unavailable)?,
                settings,
                *asset,
                gas,
                remaining_timeout,
            )
            .map_err(|_| Unavailable)?;
        *remaining_vm_gas = remaining_vm_gas.saturating_sub(outcome.fee_consumed.max(0));
        if outcome.timed_out {
            return Err(TimedOut);
        }
        let Some([.., decimals, symbol]) = outcome.stack.as_deref() else {
            return Err(Unavailable);
        };
        let metadata = decode_asset_metadata(symbol, decimals).ok_or(Unavailable)?;
        let name = match deployment {
            BalanceDeployment::Owned(c) => c.manifest.name,
            BalanceDeployment::Shared(c) => c.manifest.name.clone(),
        };
        (name, metadata)
    } else {
        let is_canonical_native = token_id == Some(contract.id) && contract.hash == *asset;
        let (name_src, native) = match deployment {
            BalanceDeployment::Shared(shared) => {
                let native = is_canonical_native.then(|| Arc::clone(&shared));
                (BalanceDeployment::Shared(shared), native)
            }
            BalanceDeployment::Owned(owned) => {
                if is_canonical_native {
                    let shared = Arc::new(owned);
                    (BalanceDeployment::Shared(Arc::clone(&shared)), Some(shared))
                } else {
                    (BalanceDeployment::Owned(owned), None)
                }
            }
        };
        let metadata = query_asset_metadata_budgeted(
            context,
            settings,
            asset,
            remaining_vm_gas,
            native,
            deadline,
        )?;
        let name = match name_src {
            BalanceDeployment::Owned(owned) => owned.manifest.name,
            BalanceDeployment::Shared(shared) => shared.manifest.name.clone(),
        };
        (name, metadata)
    };
    Ok(CachedAssetHead::new(*asset, name, symbol, decimals))
}

// Recover the v3.11.6 MemoryReader diagnostic only on a failed row.
// The shared codec still reports IoError::Format and never echoes stored bytes.
#[cold]
fn balance_decode_error(reader: &MemoryReader<'_>) -> RpcError {
    use neo_primitives::codec::var_int::read_var_int_prefix;

    let wanted = match read_var_int_prefix(reader.as_slice()) {
        Some((len, _)) if len > MAX_AMOUNT_BYTES as u64 => {
            return RpcError::internal_server_error().with_data(format!(
                "VarInt value is greater than max: {len}/{MAX_AMOUNT_BYTES}"
            ));
        }
        Some((len, width)) if len > (reader.len() - width) as u64 => len,
        Some(_) => 4, // LastUpdatedBlock follows a complete amount.
        None => match reader.as_slice().first() {
            Some(0xfd) => 2,
            Some(0xfe) => 4,
            Some(0xff) => 8,
            _ => 1,
        },
    };
    record_boundary_error(reader.position(), wanted, reader.len())
}

fn record_boundary_error(position: usize, wanted: u64, length: usize) -> RpcError {
    RpcError::internal_server_error().with_data(format!(
        "Position {position} + Wanted {wanted} is exceeded boundary({length})"
    ))
}

enum DeploymentRead {
    Empty,
    Hit(Arc<ContractState>),
    Miss(Box<[u8]>),
}

// The tracker looks up each deployment before its per-asset metadata call.
// An absent contract is skipped. A present but empty record is corrupt.
// Canonical NEO and GAS deployments are reused across requests on the same
// RpcServer only when the full stored deployment bytes match byte-for-byte.
fn balance_deployment(
    server: &RpcServer,
    snapshot: &PersistenceDataCache,
    asset: &UInt160,
) -> Result<Option<BalanceDeployment>, RpcError> {
    let key = StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, asset);
    let Some((slot, expected_id)) = native_deployment_slot(asset) else {
        let Some(item) = snapshot.get(&key) else {
            return Ok(None);
        };
        let bytes = item.value_bytes();
        if bytes.is_empty() {
            return Err(record_boundary_error(0, 1, 0));
        }
        return ContractManagement::deserialize_contract_state(&bytes)
            .map(|contract| Some(BalanceDeployment::Owned(contract)))
            .map_err(internal_error);
    };
    let cached = server.native_token_deployments[slot]
        .try_read()
        .and_then(|guard| guard.clone());
    let Some(read) = snapshot.with_value_bytes(&key, |bytes| {
        if bytes.is_empty() {
            DeploymentRead::Empty
        } else if let Some(entry) = cached.as_ref()
            && entry.bytes.as_ref() == bytes
        {
            DeploymentRead::Hit(Arc::clone(&entry.contract))
        } else {
            DeploymentRead::Miss(Box::<[u8]>::from(bytes))
        }
    }) else {
        return Ok(None);
    };
    match read {
        DeploymentRead::Empty => Err(record_boundary_error(0, 1, 0)),
        DeploymentRead::Hit(contract) => Ok(Some(BalanceDeployment::Shared(contract))),
        DeploymentRead::Miss(bytes) => {
            let contract =
                ContractManagement::deserialize_contract_state(&bytes).map_err(internal_error)?;
            if bytes.len() <= MAX_STORAGE_VALUE_SIZE
                && contract.id == expected_id
                && contract.hash == *asset
            {
                let shared = Arc::new(contract);
                let entry = Arc::new(CachedNativeDeployment {
                    bytes,
                    contract: Arc::clone(&shared),
                });
                let previous = server.native_token_deployments[slot]
                    .try_write()
                    .and_then(|mut guard| guard.replace(entry));
                drop(previous);
                return Ok(Some(BalanceDeployment::Shared(shared)));
            }
            Ok(Some(BalanceDeployment::Owned(contract)))
        }
    }
}

pub(crate) fn canonical_native_deployment(
    server: &RpcServer,
    snapshot: &PersistenceDataCache,
    asset: &UInt160,
) -> Option<Arc<ContractState>> {
    let (_, expected_id) = native_deployment_slot(asset)?;
    match balance_deployment(server, snapshot, asset).ok()?? {
        BalanceDeployment::Shared(contract)
            if contract.id == expected_id && contract.hash == *asset =>
        {
            Some(contract)
        }
        _ => None,
    }
}

const MAX_VIEW_CACHED_ASSET_METADATA: usize = 512;

#[derive(Clone)]
pub(super) struct CachedAssetHead {
    pub(super) asset: UInt160,
    pub(super) name: String,
    pub(super) symbol: Option<String>,
    pub(super) decimals: String,
    /// Pre-serialized `"{\"assethash\":...,\"name\":...,\"symbol\":...,\"decimals\":..."`
    /// without the closing brace so raw NEP-17/NEP-11 responses append fields directly.
    pub(super) json_head_prefix: Arc<[u8]>,
}

impl CachedAssetHead {
    pub(super) fn new(
        asset: UInt160,
        name: String,
        symbol: Option<String>,
        decimals: String,
    ) -> Arc<Self> {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(b"{\"assethash\":\"");
        let _ = std::io::Write::write_fmt(&mut buf, format_args!("{asset}"));
        buf.extend_from_slice(b"\",\"name\":");
        let _ = serde_json::to_writer(&mut buf, &name);
        buf.extend_from_slice(b",\"symbol\":");
        match &symbol {
            Some(sym) => {
                let _ = serde_json::to_writer(&mut buf, sym);
            }
            None => buf.extend_from_slice(b"null"),
        }
        buf.extend_from_slice(b",\"decimals\":");
        let _ = serde_json::to_writer(&mut buf, &decimals);
        Arc::new(Self {
            asset,
            name,
            symbol,
            decimals,
            json_head_prefix: buf.into(),
        })
    }
}

pub(super) struct RawBalanceEntry {
    pub(super) amount_le: Vec<u8>,
    pub(super) last_updated_block: u32,
    pub(super) token_id: Option<String>,
}

pub(super) struct RawAssetBalances {
    pub(super) head: Arc<CachedAssetHead>,
    pub(super) entries: Vec<RawBalanceEntry>,
}

#[derive(Clone)]
enum CachedAssetMetadata {
    Absent,
    MetadataFailed {
        fee_consumed: i64,
    },
    Present {
        head: Arc<CachedAssetHead>,
        fee_consumed: i64,
    },
}

#[inline]
pub(super) fn write_signed_le_decimal(bytes: &[u8], out: &mut Vec<u8>) {
    if bytes.is_empty() {
        out.push(b'0');
        return;
    }
    if bytes.len() <= 16 {
        let fill = if (bytes[bytes.len() - 1] & 0x80) != 0 {
            0xFF
        } else {
            0x00
        };
        let mut buf = [fill; 16];
        buf[..bytes.len()].copy_from_slice(bytes);
        let value = i128::from_le_bytes(buf);
        let mut dec = [0u8; 40];
        let mut pos = dec.len();
        let mut n = value.unsigned_abs();
        if n == 0 {
            out.push(b'0');
            return;
        }
        while n > 0 {
            pos -= 1;
            dec[pos] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        if value < 0 {
            pos -= 1;
            dec[pos] = b'-';
        }
        out.extend_from_slice(&dec[pos..]);
        return;
    }
    out.extend_from_slice(BigInt::from_signed_bytes_le(bytes).to_string().as_bytes());
}

#[derive(Default)]
pub(crate) struct AssetMetadataCache {
    inner: parking_lot::RwLock<
        Option<(
            (usize, u64),
            std::collections::HashMap<UInt160, CachedAssetMetadata>,
        )>,
    >,
}

impl AssetMetadataCache {
    pub(super) fn insert_metadata(
        &self,
        view: (usize, u64),
        asset: UInt160,
        head: &AssetHeadResult,
        fee_consumed: i64,
    ) {
        let entry = match head {
            Ok(head) => CachedAssetMetadata::Present {
                head: Arc::clone(head),
                fee_consumed,
            },
            // A wall-clock timeout can depend on host load. The failed
            // request still pays its GAS, but a retry on this tip can work.
            Err(MetadataFailure::TimedOut) => return,
            Err(MetadataFailure::Unavailable) => {
                CachedAssetMetadata::MetadataFailed { fee_consumed }
            }
        };
        self.insert(view, asset, entry);
    }

    fn get(&self, view: (usize, u64), asset: &UInt160) -> Option<CachedAssetMetadata> {
        self.inner.try_read().and_then(|guard| {
            guard
                .as_ref()
                .filter(|(cached_view, _)| *cached_view == view)
                .and_then(|(_, entries)| entries.get(asset).cloned())
        })
    }

    fn has_present_for_view(&self, view: (usize, u64)) -> bool {
        self.inner.try_read().is_some_and(|guard| {
            guard
                .as_ref()
                .filter(|(cached_view, _)| *cached_view == view)
                .is_some_and(|(_, entries)| {
                    entries
                        .values()
                        .any(|entry| matches!(entry, CachedAssetMetadata::Present { .. }))
                })
        })
    }

    fn insert(&self, view: (usize, u64), asset: UInt160, entry: CachedAssetMetadata) {
        if let Some(mut guard) = self.inner.try_write() {
            let (_, entries) = if guard
                .as_ref()
                .is_some_and(|(cached_view, _)| *cached_view == view)
            {
                guard.as_mut().expect("verified Some")
            } else {
                guard.insert((view, std::collections::HashMap::new()))
            };
            if entries.len() < MAX_VIEW_CACHED_ASSET_METADATA || entries.contains_key(&asset) {
                entries.insert(asset, entry);
            }
        }
    }
}

fn asset_balances_from_parts(
    asset: &UInt160,
    name: String,
    symbol: Option<String>,
    decimals: String,
) -> AssetBalances {
    AssetBalances {
        head: Map::from_iter([
            ("assethash".to_string(), Value::String(asset.to_string())),
            ("name".to_string(), Value::String(name)),
            ("symbol".to_string(), Value::from(symbol)),
            ("decimals".to_string(), Value::String(decimals)),
        ]),
        entries: Vec::new(),
    }
}

/// The balances stored for the requested account, grouped by asset, in lightweight
/// raw form so JSON-RPC raw callbacks avoid intermediate `serde_json::Map` trees.
pub(super) fn asset_balances_raw<K: BalanceKey>(
    server: &RpcServer,
    params: &[Value],
    standard: TokenStandard,
) -> Result<(UInt160, Vec<RawAssetBalances>), RpcError> {
    use neo_storage::persistence::StoreCache;
    use neo_storage::persistence::data_cache::DataCacheConfig;

    let service = tracker_service(server)?;
    if !(standard.enabled)(service.settings()) {
        return Err(RpcError::method_not_found().with_data(format!("{}balances", standard.family)));
    }

    let system = server.system();
    let settings = system.settings();
    let script_hash = parse_address_param(params, settings.address_version)?;
    let max_results = service.settings().max_results as usize;
    if max_results == 0 {
        return Ok((script_hash, Vec::new()));
    }

    let mut prefix = [0u8; 1 + UInt160::LENGTH];
    prefix[0] = (standard.prefixes)().0;
    prefix[1..].copy_from_slice(script_hash.as_byte_slice());
    // Release each MDBX tracker reader before resolving metadata in the VM.
    // A later page must still belong to the same view. The shared height
    // alone cannot detect a partial commit or writes by a legacy tracker.
    const BALANCE_SCAN_PAGE: usize = 64;
    let mut tracker_view = None;
    let mut unversioned = None;
    let mut cursor: Option<Vec<u8>> = None;
    let mut chain_snapshot: Option<Arc<dyn StoreSnapshot>> = None;
    let mut view = None;
    let mut chain_cache: Option<StoreCache> = None;
    let mut assets: BTreeMap<[u8; UInt160::LENGTH], Option<RawAssetBalances>> = BTreeMap::new();
    let mut last_missing = None;
    let mut remaining = max_results;
    let scan_cap = if max_results == 0 {
        0
    } else {
        max_results.saturating_mul(16).clamp(1024, 16_384)
    };
    let mut scanned_rows = 0usize;
    let mut remaining_vm_gas: i64 = TEST_MODE_GAS.saturating_mul(10);
    let metadata_deadline = std::time::Instant::now()
        + TrackerBase::rpc_vm_timeout()
            .saturating_mul(10)
            .min(std::time::Duration::from_secs(2));

    'pages: loop {
        if remaining == 0 || remaining_vm_gas <= 0 {
            break;
        }
        let page = {
            let tracker = match unversioned.take() {
                Some(snapshot) => snapshot,
                None => service.store().try_snapshot().map_err(internal_error)?,
            };
            let page = tracker.seek_limited_bytes(
                Some(&prefix),
                cursor.as_deref(),
                SeekDirection::Forward,
                BALANCE_SCAN_PAGE,
            );
            let current = tracker.pinned_rpc_view();
            if tracker_view.is_some() && current != tracker_view {
                return Err(RpcError::internal_server_error()
                    .with_data("Token balances changed during pagination, retry the request"));
            }
            tracker_view = current;
            if current.is_none() && page.len() == BALANCE_SCAN_PAGE {
                // Stores without a comparable view ID must reuse the reader.
                unversioned = Some(tracker);
            }
            page
        };
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        cursor = page.last().map(|(key, _)| key.clone());

        if chain_snapshot.is_none() && chain_cache.is_none() {
            let snap = system.store().try_snapshot().map_err(internal_error)?;
            view = snap.pinned_rpc_view();
            chain_snapshot = Some(snap);
        }

        for (raw_key, raw_value) in page {
            scanned_rows += 1;
            if scanned_rows > scan_cap {
                break 'pages;
            }
            let key = K::deserialize(&mut MemoryReader::new(&raw_key[1..]))
                .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;
            let mut reader = MemoryReader::new(&raw_value);
            let (amount, last_updated_block) =
                TokenBalance::read_parts(&mut reader).map_err(|_| balance_decode_error(&reader))?;
            let asset = key.asset();
            if K::COUNT_TOKENS && last_missing == Some(asset) {
                continue;
            }
            let row = match assets.entry(asset.as_bytes()) {
                Entry::Occupied(row) => row.into_mut(),
                Entry::Vacant(row) => {
                    if remaining_vm_gas <= 0 {
                        break 'pages;
                    }
                    let can_use_view_cache = view.is_some() && remaining_vm_gas >= TEST_MODE_GAS;
                    let cached = if can_use_view_cache {
                        server
                            .asset_metadata_cache
                            .get(view.expect("verified Some"), &asset)
                    } else {
                        None
                    };
                    let metadata: Option<RawAssetBalances> = match cached {
                        Some(CachedAssetMetadata::Absent) => {
                            last_missing = Some(asset);
                            continue;
                        }
                        Some(CachedAssetMetadata::MetadataFailed { fee_consumed }) => {
                            remaining_vm_gas = remaining_vm_gas.saturating_sub(fee_consumed.max(0));
                            None
                        }
                        Some(CachedAssetMetadata::Present { head, fee_consumed }) => {
                            remaining_vm_gas = remaining_vm_gas.saturating_sub(fee_consumed.max(0));
                            Some(RawAssetBalances {
                                head,
                                entries: Vec::new(),
                            })
                        }
                        None => {
                            if std::time::Instant::now() >= metadata_deadline {
                                if !K::COUNT_TOKENS
                                    && !view.is_some_and(|v| {
                                        server.asset_metadata_cache.has_present_for_view(v)
                                    })
                                {
                                    break 'pages;
                                }
                                None
                            } else {
                                let chain = chain_cache.get_or_insert_with(|| {
                                    StoreCache::new_from_snapshot_with_config(
                                        chain_snapshot
                                            .take()
                                            .expect("chain_snapshot moved once into StoreCache"),
                                        DataCacheConfig {
                                            enable_hot_key_cache: false,
                                            track_reads_in_write_cache: false,
                                            ..DataCacheConfig::default()
                                        },
                                    )
                                });
                                let snapshot = chain.data_cache();
                                let context = BalanceContext::new(snapshot);
                                let gas_before = remaining_vm_gas;
                                let Some(deployment) =
                                    balance_deployment(server, snapshot, &asset)?
                                else {
                                    if can_use_view_cache {
                                        server.asset_metadata_cache.insert(
                                            view.expect("verified Some"),
                                            asset,
                                            CachedAssetMetadata::Absent,
                                        );
                                    }
                                    last_missing = Some(asset);
                                    continue;
                                };
                                let head = indexed_asset_head(
                                    &context,
                                    settings,
                                    &asset,
                                    deployment,
                                    &mut remaining_vm_gas,
                                    metadata_deadline,
                                );
                                if can_use_view_cache {
                                    server.asset_metadata_cache.insert_metadata(
                                        view.expect("verified Some"),
                                        asset,
                                        &head,
                                        gas_before.saturating_sub(remaining_vm_gas).max(0),
                                    );
                                }
                                head.ok().map(|head| RawAssetBalances {
                                    head,
                                    entries: Vec::new(),
                                })
                            }
                        }
                    };
                    if metadata.is_none() && !K::COUNT_TOKENS {
                        continue;
                    }
                    row.insert(metadata)
                }
            };
            if let Some(row) = row {
                row.entries.push(RawBalanceEntry {
                    amount_le: amount.to_vec(),
                    last_updated_block,
                    token_id: key.token_id(),
                });
            }
            remaining -= 1;
            if remaining == 0 {
                break 'pages;
            }
        }

        if page_len < BALANCE_SCAN_PAGE {
            break;
        }
    }
    // Release the chain snapshot before the caller formats JSON.
    drop(chain_cache);
    drop(chain_snapshot);

    Ok((script_hash, assets.into_values().flatten().collect()))
}

/// The balances stored for the requested account, grouped by asset.
pub(super) fn asset_balances<K: BalanceKey>(
    server: &RpcServer,
    params: &[Value],
    standard: TokenStandard,
) -> Result<(UInt160, Vec<AssetBalances>), RpcError> {
    let (script_hash, raw_assets) = asset_balances_raw::<K>(server, params, standard)?;
    let converted = raw_assets
        .into_iter()
        .map(|raw| {
            let mut row = asset_balances_from_parts(
                &raw.head.asset,
                raw.head.name.clone(),
                raw.head.symbol.clone(),
                raw.head.decimals.clone(),
            );
            row.entries.reserve(raw.entries.len());
            for entry in raw.entries {
                let mut amount_str = Vec::with_capacity(32);
                write_signed_le_decimal(&entry.amount_le, &mut amount_str);
                let mut map = Map::from_iter([
                    (
                        "amount".to_string(),
                        Value::String(String::from_utf8(amount_str).expect("ASCII decimal")),
                    ),
                    (
                        "lastupdatedblock".to_string(),
                        json!(entry.last_updated_block),
                    ),
                ]);
                if let Some(token_id) = entry.token_id {
                    map.insert("tokenid".to_string(), Value::String(token_id));
                }
                row.entries.push(map);
            }
            row
        })
        .collect();
    Ok((script_hash, converted))
}

/// Result of a single-snapshot multi-address NEP-17 balance reconciliation.
pub(crate) struct BatchNep17BalancesSnapshot {
    pub block_index: u32,
    pub block_hash: Option<neo_primitives::UInt256>,
    pub state_root_hash: Option<neo_primitives::UInt256>,
    pub state_root_validated: Option<bool>,
    pub tracker_indexed_height: Option<u32>,
    pub tracker_binding_verified: bool,
    pub height_consistent: bool,
    pub nep17_balance_gap: Option<Nep17BalanceGap>,
    pub ncsp_balance_seed: Option<NcspBalanceSeed>,
    pub accounts: Vec<BatchNep17Account>,
}

#[derive(Clone)]
pub(crate) struct BatchNep17Account {
    pub script_hash: UInt160,
    pub balances: Vec<Value>,
    pub unclaimed_gas: String,
    /// False for known gaps, omitted rows, missing metadata or updates beyond the cursor.
    pub balances_complete: bool,
    /// A VM deadline prevented reading metadata for at least one asset.
    pub metadata_timed_out: bool,
}

/// Read every account from one tracker snapshot and resolve asset metadata
/// from one chain snapshot. The two stores can be at different heights.
pub(crate) fn nep17_balances_batch_snapshot(
    server: &RpcServer,
    addresses: &[UInt160],
) -> Result<BatchNep17BalancesSnapshot, RpcError> {
    use neo_execution::native::ledger_contract::LedgerContract;
    use neo_storage::persistence::StoreCache;
    use neo_storage::persistence::data_cache::DataCacheConfig;

    let service = tracker_service(server)?;
    if service.is_disabled() {
        return Err(internal_error(
            "TokensTracker service is disabled after an indexing error",
        ));
    }
    if !service.settings().enabled_nep17() {
        return Err(RpcError::method_not_found().with_data("getnep17balances"));
    }

    let system = server.system();
    let settings = system.settings();
    let max_results = service.settings().max_results as usize;
    let balance_prefix = Nep17Tracker::rpc_prefixes().0;

    // 1. Deduplicate addresses before scanning MDBX (preserving exact caller
    // ordering on output), read every unique account's raw balance rows from
    // one tracker snapshot, and drop the snapshot before opening the chain
    // snapshot (prevents holding two MDBX read transactions across VM calls).
    let mut unique_hashes: Vec<UInt160> = Vec::with_capacity(addresses.len());
    let mut seen_hashes: std::collections::HashSet<UInt160> =
        std::collections::HashSet::with_capacity(addresses.len());
    for &script_hash in addresses {
        if seen_hashes.insert(script_hash) {
            unique_hashes.push(script_hash);
        }
    }
    let mut raw_per_unique = Vec::with_capacity(unique_hashes.len());
    // The live watermark may already describe a later commit. Only the
    // marker stored with these rows can establish height consistency.
    let per_account_scan_cap = if max_results == 0 {
        0
    } else {
        max_results.saturating_mul(16).clamp(1024, 16_384)
    };
    let (checkpoint, nep17_balance_gap, ncsp_balance_seed) = {
        let tracker = service.store().try_snapshot().map_err(internal_error)?;
        let mut prefix = [0u8; 1 + UInt160::LENGTH];
        prefix[0] = balance_prefix;
        for &script_hash in &unique_hashes {
            prefix[1..].copy_from_slice(script_hash.as_byte_slice());
            // One row of lookahead distinguishes an exact fit from truncation.
            let rows = tracker_rows(
                tracker.as_ref(),
                &prefix,
                SeekDirection::Forward,
                None,
                max_results.max(1),
            )
            .take(per_account_scan_cap + 1)
            .collect::<Vec<_>>();
            // Failed balanceOf calls can leave a stale row or no row at all.
            let unresolved = Nep17Tracker::has_unresolved_balance(tracker.as_ref(), &script_hash);
            raw_per_unique.push((script_hash, rows, unresolved));
        }
        // An invalid binding invalidates this checkpoint. Never fall back to
        // the legacy height-only interpretation for a damaged record.
        let checkpoint = crate::tokens_tracker::TrackerCheckpoint::load(tracker.as_ref())
            .ok()
            .flatten();
        let gap = Nep17BalanceGap::read(tracker.as_ref(), system.settings().network, checkpoint);
        (checkpoint, gap, NcspBalanceSeed::load(tracker.as_ref()))
    };

    // 2. Pin one chain snapshot for tip height/hash + shared asset metadata resolution.
    let chain_snapshot = system.store().try_snapshot().map_err(internal_error)?;
    let view = chain_snapshot.pinned_rpc_view();
    let chain_cache = StoreCache::new_from_snapshot_with_config(
        chain_snapshot,
        DataCacheConfig {
            enable_hot_key_cache: false,
            track_reads_in_write_cache: false,
            ..DataCacheConfig::default()
        },
    );
    let ledger = LedgerContract::new();
    let block_index = ledger.current_index(&chain_cache).map_err(internal_error)?;
    let block_hash = ledger
        .get_block_hash_by_index(&chain_cache, block_index)
        .map_err(internal_error)?;
    let state_root = crate::rpc_helpers::state_root_at_height(&chain_cache, block_index)?;
    let state_root_hash = state_root.as_ref().map(|root| root.root_hash);
    let state_root_validated = state_root.map(|root| root.witness.is_some());
    let tracker_indexed_height = checkpoint.map(|cursor| cursor.height);
    let tracker_binding_verified = checkpoint.is_some_and(|cursor| {
        block_hash.is_some_and(|hash| cursor.verifies(system.settings().network, block_index, hash))
    });
    let mut height_consistent = checkpoint.is_some_and(|cursor| {
        cursor.height == block_index && (cursor.binding.is_none() || tracker_binding_verified)
    });
    let neo_token = NeoToken::new();
    let unclaimed_end_height = block_index
        .checked_add(1)
        .ok_or_else(|| internal_error("unclaimed GAS end height exceeds u32"))?;

    let snapshot = chain_cache.data_cache();
    let context = BalanceContext::new(snapshot);
    // Within this batch, every account depending on the same failed asset
    // must see the same reason. Only deterministic outcomes cross requests.
    let mut local_heads: std::collections::HashMap<UInt160, AssetHeadResult> =
        std::collections::HashMap::new();
    let mut remaining_vm_gas: i64 = TEST_MODE_GAS.saturating_mul(20);
    let metadata_deadline = std::time::Instant::now()
        + TrackerBase::rpc_vm_timeout()
            .saturating_mul(10)
            .min(std::time::Duration::from_secs(2));
    let mut resolved_by_account = std::collections::HashMap::with_capacity(raw_per_unique.len());

    for (script_hash, raw_balances, unresolved) in raw_per_unique {
        let mut balances = Vec::with_capacity(raw_balances.len().min(max_results));
        let mut balances_complete = !unresolved
            && nep17_balance_gap.is_none()
            && raw_balances.len() <= per_account_scan_cap;
        let mut metadata_timed_out = false;
        for (raw_key, raw_value) in raw_balances.into_iter().take(per_account_scan_cap) {
            if balances.len() >= max_results {
                balances_complete = false;
                break;
            }
            let key = Nep17BalanceKey::deserialize(&mut MemoryReader::new(&raw_key[1..]))
                .map_err(|e| RpcError::internal_server_error().with_data(e.to_string()))?;
            let mut reader = MemoryReader::new(&raw_value);
            let (amount, last_updated_block) =
                TokenBalance::read_parts(&mut reader).map_err(|_| balance_decode_error(&reader))?;
            // Each standard commits separately. On a partial commit even a
            // valid checkpoint can coexist with rows from a later block.
            if tracker_indexed_height.is_some_and(|height| last_updated_block > height) {
                height_consistent = false;
                balances_complete = false;
            }
            let asset = key.asset_script_hash;

            let head = if let Some(cached) = local_heads.get(&asset) {
                cached.clone()
            } else {
                let can_use_view_cache = view.is_some() && remaining_vm_gas >= TEST_MODE_GAS;
                let view_cached = if can_use_view_cache {
                    server
                        .asset_metadata_cache
                        .get(view.expect("verified Some"), &asset)
                } else {
                    None
                };
                let resolved = match view_cached {
                    Some(CachedAssetMetadata::Absent) => Err(MetadataFailure::Unavailable),
                    Some(CachedAssetMetadata::MetadataFailed { fee_consumed }) => {
                        remaining_vm_gas = remaining_vm_gas.saturating_sub(fee_consumed.max(0));
                        Err(MetadataFailure::Unavailable)
                    }
                    Some(CachedAssetMetadata::Present { head, fee_consumed }) => {
                        remaining_vm_gas = remaining_vm_gas.saturating_sub(fee_consumed.max(0));
                        Ok(head)
                    }
                    None if remaining_vm_gas <= 0 => {
                        return Err(internal_error(
                            "VM metadata gas budget exhausted during batch balance reconciliation; split the address batch",
                        ));
                    }
                    None if std::time::Instant::now() >= metadata_deadline => {
                        Err(MetadataFailure::TimedOut)
                    }
                    None => {
                        let gas_before = remaining_vm_gas;
                        match balance_deployment(server, snapshot, &asset)? {
                            None => {
                                if can_use_view_cache {
                                    server.asset_metadata_cache.insert(
                                        view.expect("verified Some"),
                                        asset,
                                        CachedAssetMetadata::Absent,
                                    );
                                }
                                Err(MetadataFailure::Unavailable)
                            }
                            Some(deployment) => {
                                let head = indexed_asset_head(
                                    &context,
                                    settings,
                                    &asset,
                                    deployment,
                                    &mut remaining_vm_gas,
                                    metadata_deadline,
                                );
                                if can_use_view_cache {
                                    server.asset_metadata_cache.insert_metadata(
                                        view.expect("verified Some"),
                                        asset,
                                        &head,
                                        gas_before.saturating_sub(remaining_vm_gas).max(0),
                                    );
                                }
                                head
                            }
                        }
                    }
                };
                local_heads.insert(asset, resolved.clone());
                resolved
            };

            let head = match head {
                Ok(head) => head,
                Err(reason) => {
                    balances_complete = false;
                    metadata_timed_out |= reason == MetadataFailure::TimedOut;
                    continue;
                }
            };
            let mut amount_str = Vec::with_capacity(32);
            write_signed_le_decimal(amount, &mut amount_str);
            balances.push(json!({
                "assethash": head.asset.to_string(),
                "name": head.name,
                "symbol": head.symbol,
                "decimals": head.decimals,
                "amount": String::from_utf8(amount_str).expect("ASCII decimal"),
                "lastupdatedblock": last_updated_block,
            }));
        }
        let unclaimed_gas = neo_token
            .unclaimed_gas(&chain_cache, &script_hash, unclaimed_end_height)
            .map_err(|err| internal_error(err.to_string()))?
            .to_string();
        resolved_by_account.insert(
            script_hash,
            BatchNep17Account {
                script_hash,
                balances,
                unclaimed_gas,
                balances_complete,
                metadata_timed_out,
            },
        );
    }
    // The source is advisory. A legacy cursor, incomplete observation or
    // unavailable historical hash cannot establish the origin of this view.
    let ncsp_balance_seed = ncsp_balance_seed.filter(|seed| {
        tracker_binding_verified
            && height_consistent
            && seed.network == settings.network
            && seed.cutoff_height <= block_index
            && ledger
                .get_block_hash_by_index(&chain_cache, seed.cutoff_height)
                .ok()
                .flatten()
                == Some(seed.cutoff_hash)
    });
    drop(chain_cache);

    let accounts_out = addresses
        .iter()
        .map(|hash| resolved_by_account[hash].clone())
        .collect();

    Ok(BatchNep17BalancesSnapshot {
        block_index,
        block_hash,
        state_root_hash,
        state_root_validated,
        tracker_indexed_height,
        tracker_binding_verified,
        height_consistent,
        nep17_balance_gap,
        ncsp_balance_seed,
        accounts: accounts_out,
    })
}

#[cfg(test)]
pub(super) fn query_asset_metadata(
    snapshot: &PersistenceDataCache,
    settings: &neo_protocol::ProtocolSettings,
    asset: &UInt160,
) -> Option<(Option<String>, String)> {
    let mut budget = TEST_MODE_GAS;
    query_asset_metadata_budgeted(
        &BalanceContext::new(snapshot),
        settings,
        asset,
        &mut budget,
        None,
        std::time::Instant::now() + TrackerBase::rpc_vm_timeout(),
    )
    .ok()
}

pub(super) fn query_asset_metadata_budgeted(
    context: &BalanceContext<'_>,
    settings: &neo_protocol::ProtocolSettings,
    asset: &UInt160,
    remaining_vm_gas: &mut i64,
    native: Option<Arc<ContractState>>,
    deadline: std::time::Instant,
) -> Result<(Option<String>, String), MetadataFailure> {
    use MetadataFailure::{TimedOut, Unavailable};
    let per_asset_timeout = TrackerBase::rpc_vm_timeout();
    let remaining_timeout = deadline
        .saturating_duration_since(std::time::Instant::now())
        .min(per_asset_timeout);
    if remaining_timeout.is_zero() {
        return Err(TimedOut);
    }
    let per_call_gas = (*remaining_vm_gas).clamp(0, TEST_MODE_GAS);
    if per_call_gas <= 0 {
        return Err(Unavailable);
    }
    let block = context.block(settings).ok_or(Unavailable)?;
    let mut script = ScriptBuilder::new();
    emit_contract_call(&mut script, asset, "decimals").map_err(|_| Unavailable)?;
    emit_contract_call(&mut script, asset, "symbol").map_err(|_| Unavailable)?;

    // A fault can consume GAS too. Retain the engine long enough to debit
    // this request's budget, then discard every non-HALT result as before.
    let script = script.into_array();
    let engine = if let Some(native) = native {
        TrackerBase::run_native_metadata_with_timeout(
            context.snapshot,
            block,
            settings,
            per_call_gas,
            script,
            native,
            remaining_timeout,
        )
        .map_err(|_| Unavailable)?
    } else {
        TrackerBase::run_script_allow_fault_with_timeout(
            context.snapshot,
            Some(block),
            settings,
            per_call_gas,
            &script,
            None,
            remaining_timeout,
        )
        .map_err(|_| Unavailable)?
    };
    *remaining_vm_gas = remaining_vm_gas.saturating_sub(engine.fee_consumed().max(0));
    if engine.execution_timed_out() {
        return Err(TimedOut);
    }
    if engine.state() != VMState::HALT {
        return Err(Unavailable);
    }

    let result_stack = engine.result_stack();
    let symbol_item = result_stack.peek(0).map_err(|_| Unavailable)?;
    let decimals_item = result_stack.peek(1).map_err(|_| Unavailable)?;
    decode_asset_metadata(symbol_item, decimals_item).ok_or(Unavailable)
}

fn decode_asset_metadata(
    symbol_item: &StackItem,
    decimals_item: &StackItem,
) -> Option<(Option<String>, String)> {
    // v3.11.6 uses GetString() and GetInteger().ToString(). A null symbol
    // is valid, and decimals preserve the full signed VM integer range.
    let symbol = if matches!(symbol_item, StackItem::Null) {
        None
    } else {
        let bytes = super::property_bytes(symbol_item).ok()?;
        Some(String::from_utf8(bytes.into_owned()).ok()?)
    };
    let decimals = match decimals_item {
        StackItem::Integer(value) => value.to_string(),
        _ => decimals_item.as_integer().ok()?.to_string(),
    };

    Some((symbol, decimals))
}

pub(super) fn emit_contract_call(
    builder: &mut ScriptBuilder,
    contract: &UInt160,
    method: &str,
) -> Result<(), RpcError> {
    // Match EmitDynamicCall's empty argument list and its exact VM fee.
    builder.emit_opcode(OpCode::NEWARRAY0);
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

    #[test]
    fn heavy_metadata_expired_deadline_times_out_immediately() {
        let store = std::sync::Arc::new(
            neo_storage::persistence::providers::memory_store::MemoryStore::new(),
        );
        let cache = neo_storage::persistence::StoreCache::new(store);
        let ctx = super::BalanceContext::new(cache.data_cache());
        let mut gas = super::TEST_MODE_GAS;
        let past = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(1))
            .unwrap();
        let err = super::query_asset_metadata_budgeted(
            &ctx,
            &neo_protocol::ProtocolSettings::default(),
            &neo_primitives::UInt160::zero(),
            &mut gas,
            None,
            past,
        )
        .unwrap_err();
        assert_eq!(err, super::MetadataFailure::TimedOut);
        assert_eq!(gas, super::TEST_MODE_GAS);
    }
}
