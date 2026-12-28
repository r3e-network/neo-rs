//! ApplicationLogs service for capturing execution logs and serving RPC queries.

use crate::serialization::stack_item_json::stack_item_rpc_json;
use neo_execution::ledger::ApplicationExecuted;
use neo_primitives::{TriggerType, UINT256_SIZE, UInt256, panic_message};
use neo_protocol::payloads::Block as ExecutionBlock;
use neo_storage::persistence::{
    PersistenceDataCache, Store, StoreSnapshot, with_exclusive_snapshot,
};
use neo_system::NeoSystem;
use neo_system::events::handlers::{CommittedHandler, CommittingHandler};
use neo_vm::NotifyEventArgs;
use neo_vm::VmState as VMState;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tracing::{error, warn};

use super::ApplicationLogsSettings;

mod fault_messages;
mod gap;
mod handlers;
mod json;
mod snapshot;
#[cfg(test)]
mod tests;
mod tip;
mod types;

pub(crate) use fault_messages::{csharp_fault_exception_message, unwrap_interop_service_error};
use fault_messages::{normalize_stored_fault_exceptions, promote_native_persist_vmstate};
use json::{notification_to_json, trigger_to_string, vm_state_to_string};
pub use tip::ApplicationLogsTip;
pub use types::{
    AcceptedFlush, DEFAULT_ACCEPTED_BYTE_CAP, ImportSessionOutcome, LogsFlushTelemetry,
    PersistenceUnitOutcome,
};
use types::{AcceptedLogs, OpenUnit, StagedLog};

/// ApplicationLogs storage and commit handler.
pub struct ApplicationLogsService {
    settings: ApplicationLogsSettings,
    store: Arc<dyn Store>,
    /// Active online-mode write snapshot together with the block watermark
    /// `(height, hash)` being committed (used for the durable online cursor and
    /// for sliding-window pruning when `retention_blocks` is set).
    snapshot: Mutex<Option<(Arc<dyn StoreSnapshot>, Option<(u32, UInt256)>)>>,
    disabled: AtomicBool,
    /// Monotonic count of handler errors or panics observed since startup.
    error_count: AtomicU64,
    /// Failed staging only matters if the ledger commits that block.
    failed_staging: AtomicU64,
    /// First known missing callback, as height + 1. Zero means none.
    committed_gap: AtomicU64,
    /// Last committed block height plus one, or zero before any block is indexed.
    last_indexed_height: AtomicU64,
    /// Records promoted by finished units plus the import session state.
    accepted: Mutex<AcceptedLogs>,
    /// The import-scoped persistence unit, when one is open.
    unit: Mutex<Option<OpenUnit>>,
}

impl std::fmt::Debug for ApplicationLogsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplicationLogsService")
            .field("settings", &self.settings)
            .field("disabled", &self.disabled.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ApplicationLogsService {
    const PREFIX_BLOCK: u8 = 0x40;
    const PREFIX_TX: u8 = 0x41;
    /// Height-to-hashes index (`0x42 || height_be -> [block_hash(32) || tx_count_le(4) || tx_hash(32)*]`),
    /// written only when `retention_blocks` is enabled so sliding-window pruning
    /// deletes expired block & transaction logs in O(expired blocks).
    const PREFIX_HEIGHT_INDEX: u8 = 0x42;
    /// Durable height cursor (`0x43 -> height_be(4) || block_hash(32)`).
    /// Written in the same store commit as the log records it covers — online
    /// `commit_batch`, import `write_accepted`, and `commit_external_batch` —
    /// so a crash cannot leave durable logs without a persisted tip.
    const PREFIX_DURABLE_CURSOR: u8 = 0x43;
    /// NCSP cutoff imported without execution. This is never a receipt or cursor.
    const PREFIX_NCSP_ANCHOR: u8 = 0x44;
    /// A committed block lost its logs. Later receipts cannot certify coverage.
    const PREFIX_COMMITTED_GAP: u8 = 0x45;
    /// Standard Zstd frame magic; unambiguous against UTF-8 JSON objects (`{`).
    const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
    const ZSTD_MIN_BYTES: usize = 128;
    const ZSTD_LEVEL: i32 = 3;
    const MAX_APPLICATION_LOG_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

    /// Creates a new ApplicationLogs service.
    pub fn new(settings: ApplicationLogsSettings, store: Arc<dyn Store>) -> Self {
        Self::try_new(settings, store).expect("failed to read ApplicationLogs startup cursor")
    }

    /// Opens a service while surfacing backend snapshot failures to the caller.
    pub fn try_new(
        settings: ApplicationLogsSettings,
        store: Arc<dyn Store>,
    ) -> neo_storage::StorageResult<Self> {
        let snapshot = store.try_snapshot()?;
        let committed_gap = Self::gap_height_in(snapshot.as_ref());
        let initial_height = Self::load_store_watermark_from(snapshot.as_ref())
            .map_or(0, |(height, _)| u64::from(height) + 1);
        Ok(Self {
            settings,
            store,
            snapshot: Mutex::new(None),
            disabled: AtomicBool::new(false),
            error_count: AtomicU64::new(0),
            failed_staging: AtomicU64::new(0),
            committed_gap: AtomicU64::new(committed_gap.map_or(0, |h| u64::from(h) + 1)),
            last_indexed_height: AtomicU64::new(initial_height),
            accepted: Mutex::new(AcceptedLogs::default()),
            unit: Mutex::new(None),
        })
    }

    /// Returns `true` when the service disabled itself after an error/panic.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Acquire)
    }

    /// Returns the total number of handler errors or panics observed since startup.
    #[must_use]
    pub fn error_count(&self) -> u64 {
        self.error_count.load(Ordering::Relaxed)
    }

    /// Returns the highest durably indexed block height, if any.
    #[must_use]
    pub fn last_indexed_height(&self) -> Option<u32> {
        let raw = self.last_indexed_height.load(Ordering::Acquire);
        raw.checked_sub(1).and_then(|h| u32::try_from(h).ok())
    }

    fn record_indexed_height(&self, height: u32) {
        self.last_indexed_height
            .fetch_max(u64::from(height) + 1, Ordering::AcqRel);
    }

    /// Returns the settings in use.
    pub fn settings(&self) -> &ApplicationLogsSettings {
        &self.settings
    }

    /// Wipes every persisted key from the ApplicationLogs store, flushes
    /// durably, and resets in-memory buffers/watermarks (used on NCSP rollback).
    pub fn reset_store_after_rollback(&self) -> Result<(), String> {
        *self.snapshot.lock() = None;
        *self.unit.lock() = None;
        *self.accepted.lock() = AcceptedLogs::default();
        neo_storage::persistence::store_snapshot::clear_store_for_recovery(
            self.store.as_ref(),
            None,
        )?;
        self.last_indexed_height.store(0, Ordering::Release);
        self.failed_staging.store(0, Ordering::Release);
        self.committed_gap.store(0, Ordering::Release);
        Ok(())
    }

    /// Returns the active sliding-window retention in blocks (`None` if disabled or 0).
    pub fn retention_blocks(&self) -> Option<u32> {
        self.settings.retention_blocks.filter(|&w| w > 0)
    }

    fn encode_log_payload(json_bytes: Vec<u8>) -> Vec<u8> {
        if json_bytes.len() >= Self::ZSTD_MIN_BYTES
            && let Ok(compressed) = neo_primitives::codec::compression::compress_zstd_level(
                &json_bytes,
                Self::ZSTD_LEVEL,
            )
            && compressed.len() < json_bytes.len()
        {
            return compressed;
        }
        json_bytes
    }

    pub(super) fn decompress_log_bytes(raw: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
        if raw.starts_with(&Self::ZSTD_MAGIC) {
            let decoded = neo_primitives::codec::compression::decompress(
                raw,
                neo_primitives::codec::compression::CompressionAlgorithm::Zstd,
                Self::MAX_APPLICATION_LOG_DECOMPRESSED_BYTES,
            )
            .ok()?;
            Some(std::borrow::Cow::Owned(decoded))
        } else {
            Some(std::borrow::Cow::Borrowed(raw))
        }
    }

    pub(super) fn decode_log_payload(raw: &[u8]) -> Option<Value> {
        let bytes = Self::decompress_log_bytes(raw)?;
        serde_json::from_slice(&bytes).ok()
    }

    fn height_index_key(height: u32) -> Vec<u8> {
        let mut key = Vec::with_capacity(5);
        key.push(Self::PREFIX_HEIGHT_INDEX);
        key.extend_from_slice(&height.to_be_bytes());
        key
    }

    fn durable_cursor_key() -> Vec<u8> {
        vec![Self::PREFIX_DURABLE_CURSOR]
    }

    fn encode_durable_cursor(height: u32, block_hash: &UInt256) -> Vec<u8> {
        let mut out = Vec::with_capacity(36);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(block_hash.as_byte_slice());
        out
    }

    fn decode_durable_cursor(raw: &[u8]) -> Option<(u32, UInt256)> {
        if raw.len() != 36 {
            return None;
        }
        let height = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let block_hash = UInt256::from_bytes(&raw[4..36]).ok()?;
        Some((height, block_hash))
    }

    /// Loads the durable ApplicationLogs height cursor from the store.
    ///
    /// Prefers the explicit online cursor key; falls back to the highest
    /// `PREFIX_HEIGHT_INDEX` entry when only retention indexing is present
    /// (e.g. nodes that wrote height indices before the cursor key existed).
    fn load_store_watermark(&self) -> Option<(u32, UInt256)> {
        Self::load_store_watermark_from(self.store.snapshot().as_ref())
    }

    fn load_store_watermark_from(snapshot: &dyn StoreSnapshot) -> Option<(u32, UInt256)> {
        if let Some(raw) = snapshot.try_get(&Self::durable_cursor_key())
            && let Some(cursor) = Self::decode_durable_cursor(&raw)
        {
            return Some(cursor);
        }
        // A retention index can include receipts beyond a failed callback.
        if Self::gap_height_in(snapshot).is_some() {
            return None;
        }
        Self::scan_highest_height_index(snapshot)
    }

    fn scan_highest_height_index(snapshot: &dyn StoreSnapshot) -> Option<(u32, UInt256)> {
        use neo_storage::types::SeekDirection;

        let prefix = vec![Self::PREFIX_HEIGHT_INDEX];
        // Keys are `0x42 || height_be(4)`, so a backward prefix scan reaches the
        // highest indexed height in O(1) without decoding earlier blocks.
        for (key, value) in snapshot.find(Some(&prefix), SeekDirection::Backward) {
            if key.len() != 5 || key[0] != Self::PREFIX_HEIGHT_INDEX {
                continue;
            }
            let height = u32::from_be_bytes([key[1], key[2], key[3], key[4]]);
            if let Some((block_hash, _)) = Self::decode_height_index(&value) {
                return Some((height, block_hash));
            }
        }
        None
    }

    fn write_durable_cursor_in_snapshot(
        &self,
        snapshot: &mut dyn StoreSnapshot,
        height: u32,
        block_hash: &UInt256,
    ) -> Result<(), String> {
        if let Some(missing) = self.gap_height()
            && height >= missing
        {
            return Err(format!(
                "cannot certify logs at height {height} after a missed callback at {missing}"
            ));
        }
        snapshot
            .put(
                Self::durable_cursor_key(),
                Self::encode_durable_cursor(height, block_hash),
            )
            .map_err(|err| format!("failed to write application logs durable cursor: {err}"))
    }

    fn encode_height_index(block_hash: &UInt256, tx_hashes: &[UInt256]) -> Vec<u8> {
        let mut out = Vec::with_capacity(36 + tx_hashes.len() * 32);
        out.extend_from_slice(block_hash.as_byte_slice());
        out.extend_from_slice(&(tx_hashes.len() as u32).to_le_bytes());
        for tx_hash in tx_hashes {
            out.extend_from_slice(tx_hash.as_byte_slice());
        }
        out
    }

    fn decode_height_index(raw: &[u8]) -> Option<(UInt256, Vec<UInt256>)> {
        if raw.len() < 36 {
            return None;
        }
        let block_hash = UInt256::from_bytes(&raw[..32]).ok()?;
        let tx_count = u32::from_le_bytes([raw[32], raw[33], raw[34], raw[35]]) as usize;
        let expected = 36usize.checked_add(tx_count.checked_mul(32)?)?;
        if raw.len() != expected {
            return None;
        }
        let mut tx_hashes = Vec::with_capacity(tx_count);
        let mut offset = 36usize;
        for _ in 0..tx_count {
            tx_hashes.push(UInt256::from_bytes(&raw[offset..offset + 32]).ok()?);
            offset += 32;
        }
        Some((block_hash, tx_hashes))
    }

    fn prune_entries_through_in_snapshot(
        snapshot: &mut dyn StoreSnapshot,
        cutoff: u32,
    ) -> Result<u64, String> {
        use neo_storage::types::SeekDirection;

        let prefix = vec![Self::PREFIX_HEIGHT_INDEX];
        let mut expired: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for (key, value) in snapshot.find(Some(&prefix), SeekDirection::Forward) {
            if key.len() != 5 || key[0] != Self::PREFIX_HEIGHT_INDEX {
                break;
            }
            let height = u32::from_be_bytes([key[1], key[2], key[3], key[4]]);
            if height > cutoff {
                break;
            }
            expired.push((key, value));
        }

        let mut pruned_blocks = 0u64;
        for (idx_key, raw) in expired {
            if let Some((block_hash, tx_hashes)) = Self::decode_height_index(&raw) {
                let mut bk = Vec::with_capacity(33);
                bk.push(Self::PREFIX_BLOCK);
                bk.extend_from_slice(block_hash.as_byte_slice());
                snapshot
                    .delete(bk)
                    .map_err(|err| format!("failed to prune block application log: {err}"))?;
                for tx_hash in tx_hashes {
                    let mut tk = Vec::with_capacity(33);
                    tk.push(Self::PREFIX_TX);
                    tk.extend_from_slice(tx_hash.as_byte_slice());
                    snapshot
                        .delete(tk)
                        .map_err(|err| format!("failed to prune tx application log: {err}"))?;
                }
            }
            snapshot
                .delete(idx_key)
                .map_err(|err| format!("failed to prune application log height index: {err}"))?;
            pruned_blocks = pruned_blocks.saturating_add(1);
        }
        Ok(pruned_blocks)
    }

    /// Prunes all height-indexed block and transaction logs strictly below `min_kept_height`.
    pub fn prune_below_height(
        &self,
        min_kept_height: u32,
    ) -> Result<u64, crate::rpc_error::RpcError> {
        let Some(cutoff) = min_kept_height.checked_sub(1) else {
            return Ok(0);
        };
        let mut write = self.store.snapshot();
        with_exclusive_snapshot(&mut write, "application logs prune", |snapshot| {
            let pruned = Self::prune_entries_through_in_snapshot(snapshot, cutoff)?;
            if pruned > 0 {
                snapshot
                    .try_commit()
                    .map_err(|err| format!("application logs prune commit failed: {err}"))?;
            }
            Ok(pruned)
        })
        .map_err(|err| crate::rpc_error::RpcError::internal_server_error().with_data(err))
    }

    /// Returns a handle to the backing store.
    pub fn store(&self) -> Arc<dyn Store> {
        Arc::clone(&self.store)
    }

    /// Returns the stored block log JSON, if present.
    pub fn get_block_log(&self, hash: &UInt256) -> Option<Value> {
        self.read_log(Self::PREFIX_BLOCK, hash)
    }

    /// Returns the stored transaction log JSON, if present.
    pub fn get_transaction_log(&self, hash: &UInt256) -> Option<Value> {
        self.read_log(Self::PREFIX_TX, hash)
    }

    fn block_log_key(hash: &UInt256) -> [u8; 1 + UINT256_SIZE] {
        let mut key = [0; 1 + UINT256_SIZE];
        key[0] = Self::PREFIX_BLOCK;
        key[1..].copy_from_slice(hash.as_byte_slice());
        key
    }

    /// Only for invalid RPC filters: distinguish a missing container without
    /// loading large log payloads. Valid requests still decode and verify IDs.
    pub(crate) fn has_application_log(&self, hash: &UInt256) -> neo_storage::StorageResult<bool> {
        let snapshot = self.store.try_snapshot()?;
        let mut key = Self::block_log_key(hash);
        if snapshot.has_record_bytes(&key) {
            return Ok(true);
        }
        key[0] = Self::PREFIX_TX;
        Ok(snapshot.has_record_bytes(&key))
    }

    fn read_checked_log(
        snapshot: &dyn StoreSnapshot,
        prefix: u8,
        hash: &UInt256,
    ) -> neo_storage::StorageResult<Option<Value>> {
        let mut key = Self::block_log_key(hash);
        key[0] = prefix;
        let Some(log) = snapshot
            .try_get_bytes(&key)
            .as_deref()
            .and_then(Self::decode_log_payload)
        else {
            return Ok(None);
        };
        Self::check_log_identity(&log, prefix, hash)?;
        Ok(Some(log))
    }

    fn check_log_identity(
        log: &Value,
        prefix: u8,
        hash: &UInt256,
    ) -> neo_storage::StorageResult<()> {
        let (identity, other) = if prefix == Self::PREFIX_TX {
            ("txid", "blockhash")
        } else {
            ("blockhash", "txid")
        };

        // Legacy records may omit both IDs. If the expected ID is present it
        // takes precedence over metadata such as a transaction's block hash.
        let matches = match log.get(identity) {
            Some(Value::String(id)) => UInt256::parse(id).is_ok_and(|stored| stored == *hash),
            None | Some(Value::Null) => log.get(other).is_none_or(Value::is_null),
            _ => false,
        };
        if !matches {
            return Err(neo_storage::StorageError::serialization(
                "application log identity conflicts with its storage key",
            ));
        }
        Ok(())
    }

    /// Read a committed transaction log, checking its stored identity when present.
    pub fn try_get_transaction_log(
        &self,
        hash: &UInt256,
    ) -> neo_storage::StorageResult<Option<Value>> {
        let snapshot = self.store.try_snapshot()?;
        Self::read_checked_log(snapshot.as_ref(), Self::PREFIX_TX, hash)
    }

    fn read_block_and_tx_logs_in_snapshot(
        snapshot: &dyn StoreSnapshot,
        block_hash: &UInt256,
        tx_hashes: &[UInt256],
    ) -> neo_storage::StorageResult<(Option<Value>, Vec<(UInt256, Option<Value>)>)> {
        let block_log = Self::read_checked_log(snapshot, Self::PREFIX_BLOCK, block_hash)?;
        let mut tx_logs = Vec::with_capacity(tx_hashes.len());
        for tx_hash in tx_hashes {
            let log = Self::read_checked_log(snapshot, Self::PREFIX_TX, tx_hash)?;
            tx_logs.push((*tx_hash, log));
        }
        Ok((block_log, tx_logs))
    }

    /// Reads the block log and every transaction log in `tx_hashes` from one
    /// single committed store snapshot so callers cannot observe torn reads.
    pub(crate) fn get_block_and_tx_logs_atomic(
        &self,
        block_hash: &UInt256,
        tx_hashes: &[UInt256],
    ) -> neo_storage::StorageResult<(Option<Value>, Vec<(UInt256, Option<Value>)>)> {
        let snapshot = self.store.try_snapshot()?;
        Self::read_block_and_tx_logs_in_snapshot(snapshot.as_ref(), block_hash, tx_hashes)
    }

    /// Reads multiple blocks' logs and all of their transaction logs from one
    /// single committed store snapshot (zero cross-block snapshot skew).
    #[allow(clippy::type_complexity)]
    pub(crate) fn get_blocks_and_tx_logs_atomic(
        &self,
        blocks: &[(UInt256, Vec<UInt256>)],
    ) -> neo_storage::StorageResult<Vec<(Option<Value>, Vec<(UInt256, Option<Value>)>)>> {
        let snapshot = self.store.try_snapshot()?;
        let mut out = Vec::with_capacity(blocks.len());
        for (block_hash, tx_hashes) in blocks {
            out.push(Self::read_block_and_tx_logs_in_snapshot(
                snapshot.as_ref(),
                block_hash,
                tx_hashes,
            )?);
        }
        Ok(out)
    }

    /// Resolve the RPC's block-first lookup against one committed view. A
    /// missing or undecodable block log still falls back to the transaction.
    pub(crate) fn get_application_log(
        &self,
        hash: &UInt256,
    ) -> neo_storage::StorageResult<Option<Value>> {
        let snapshot = self.store.try_snapshot()?;
        if let Some(log) = Self::read_checked_log(snapshot.as_ref(), Self::PREFIX_BLOCK, hash)? {
            return Ok(Some(log));
        }
        Self::read_checked_log(snapshot.as_ref(), Self::PREFIX_TX, hash)
    }

    /// Zero-DOM raw JSON variant of [`Self::get_application_log`] for unfiltered
    /// RPC reads. Decompresses (when Zstd-framed), verifies strict JSON syntax
    /// and container identity without constructing a `serde_json::Value` tree,
    /// and returns the JSON bytes directly.
    pub(crate) fn get_application_log_raw(
        &self,
        hash: &UInt256,
    ) -> neo_storage::StorageResult<Option<Vec<u8>>> {
        let mut key = Self::block_log_key(hash);
        let snapshot = self.store.try_snapshot()?;
        let (bytes, identity_match) = if let Some(raw) = snapshot.try_get_bytes(&key)
            && let Some(decompressed) = Self::decompress_log_bytes(&raw)
            && let Some(matched) =
                Self::validate_log_identity(&decompressed, "blockhash", "txid", hash)
        {
            drop(snapshot);
            (decompressed.into_owned(), matched)
        } else {
            key[0] = Self::PREFIX_TX;
            let raw = snapshot.try_get_bytes(&key);
            drop(snapshot);
            let Some(raw) = raw else {
                return Ok(None);
            };
            let Some(decompressed) = Self::decompress_log_bytes(&raw) else {
                return Ok(None);
            };
            let Some(matched) =
                Self::validate_log_identity(&decompressed, "txid", "blockhash", hash)
            else {
                return Ok(None);
            };
            (decompressed.into_owned(), matched)
        };
        if !identity_match {
            return Err(neo_storage::StorageError::serialization(
                "application log identity conflicts with its storage key",
            ));
        }
        Ok(Some(bytes))
    }

    /// Validates that `json_bytes` is syntactically valid JSON and checks the
    /// top-level `identity`/`other` container fields without allocating a DOM
    /// for `executions`, `notifications`, or `stack`. Returns `None` on invalid
    /// JSON, `Some(true)` on matching identity, and `Some(false)` on conflict.
    fn validate_log_identity(
        json_bytes: &[u8],
        identity: &'static str,
        other: &'static str,
        expected: &UInt256,
    ) -> Option<bool> {
        use serde::de::{
            self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor,
        };

        enum FieldVal {
            Null,
            Str(String),
            Other,
        }

        struct FieldValSeed;
        impl<'de> DeserializeSeed<'de> for FieldValSeed {
            type Value = FieldVal;
            fn deserialize<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<FieldVal, D::Error> {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = FieldVal;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("any JSON value")
                    }
                    fn visit_unit<E: de::Error>(self) -> Result<FieldVal, E> {
                        Ok(FieldVal::Null)
                    }
                    fn visit_none<E: de::Error>(self) -> Result<FieldVal, E> {
                        Ok(FieldVal::Null)
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<FieldVal, E> {
                        Ok(FieldVal::Str(v.to_owned()))
                    }
                    fn visit_string<E: de::Error>(self, v: String) -> Result<FieldVal, E> {
                        Ok(FieldVal::Str(v))
                    }
                    fn visit_bool<E: de::Error>(self, _: bool) -> Result<FieldVal, E> {
                        Ok(FieldVal::Other)
                    }
                    fn visit_i64<E: de::Error>(self, _: i64) -> Result<FieldVal, E> {
                        Ok(FieldVal::Other)
                    }
                    fn visit_u64<E: de::Error>(self, _: u64) -> Result<FieldVal, E> {
                        Ok(FieldVal::Other)
                    }
                    fn visit_f64<E: de::Error>(self, _: f64) -> Result<FieldVal, E> {
                        Ok(FieldVal::Other)
                    }
                    fn visit_seq<A: SeqAccess<'de>>(
                        self,
                        mut seq: A,
                    ) -> Result<FieldVal, A::Error> {
                        while seq.next_element::<IgnoredAny>()?.is_some() {}
                        Ok(FieldVal::Other)
                    }
                    fn visit_map<A: MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<FieldVal, A::Error> {
                        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                        Ok(FieldVal::Other)
                    }
                }
                deserializer.deserialize_any(V)
            }
        }

        struct TopVisitor {
            identity: &'static str,
            other: &'static str,
        }
        impl<'de> Visitor<'de> for TopVisitor {
            type Value = (Option<FieldVal>, Option<FieldVal>);
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut id_val = None;
                let mut other_val = None;
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    if key.as_ref() == self.identity {
                        id_val = Some(map.next_value_seed(FieldValSeed)?);
                    } else if key.as_ref() == self.other {
                        other_val = Some(map.next_value_seed(FieldValSeed)?);
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok((id_val, other_val))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok((None, None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok((None, None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok((None, None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok((None, None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok((None, None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok((None, None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok((None, None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok((None, None))
            }
        }

        let mut de = serde_json::Deserializer::from_slice(json_bytes);
        let (id_val, other_val) = de.deserialize_any(TopVisitor { identity, other }).ok()?;
        de.end().ok()?;

        let matches = match id_val {
            Some(FieldVal::Str(id)) => UInt256::parse(&id).is_ok_and(|stored| stored == *expected),
            None | Some(FieldVal::Null) => matches!(other_val, None | Some(FieldVal::Null)),
            Some(FieldVal::Other) => false,
        };
        Some(matches)
    }

    fn start_batch(&self) {
        // If the previous ledger write rolled back, no committed callback
        // consumed its staging failure. A retry starts with an independent view.
        self.failed_staging.store(0, Ordering::Release);
        if self.unit.lock().is_some() {
            // A persistence unit stages its own records. Installing a snapshot
            // here would commit them before the chain commit is known.
            return;
        }
        let mut guard = self.snapshot.lock();
        *guard = Some((self.store.snapshot(), None));
    }

    /// Opens an import-scoped persistence unit.
    ///
    /// From this point on, committed callbacks stage their records in memory
    /// instead of committing them to the logs database, so the unit can be
    /// discarded if the matching chain commit fails. Online operation never
    /// opens a unit and keeps its per-block snapshot/commit behaviour.
    pub fn begin_persistence_unit(&self) -> PersistenceUnitOutcome {
        let mut unit = self.unit.lock();
        if unit.is_some() {
            return PersistenceUnitOutcome::AlreadyOpen;
        }
        *unit = Some(OpenUnit::default());
        // A standalone block may have left a snapshot behind; it must not absorb
        // records that belong to this unit.
        self.snapshot.lock().take();
        PersistenceUnitOutcome::Started
    }

    /// Closes the open unit after its physical chain commit succeeded.
    ///
    /// Every staged record becomes accepted-pending: eligible for the next
    /// [`Self::flush_accepted`] but still reversible until that flush runs.
    /// Inside an import session nothing is committed here, so consecutive units
    /// accumulate into one logs write per checkpoint. When the promoted records
    /// push the pending set past the byte cap the commit happens immediately, so
    /// a long checkpoint interval cannot grow the set without bound.
    ///
    /// Returns the commit error of an automatic flush; the records are then left
    /// pending, exactly as a failed explicit flush leaves them.
    ///
    /// An automatic commit is the only case where records reach the logs database
    /// before the next checkpoint's chain flush. That trade-off bounds the memory
    /// a very long checkpoint interval can pin, at the cost of the logs possibly
    /// leading the chain by at most one interval if a crash loses the chain
    /// memtable. The opposite direction — logs behind the chain — is what the
    /// importer detects on resume.
    pub fn finish_persistence_unit(
        &self,
    ) -> Result<PersistenceUnitOutcome, crate::rpc_error::RpcError> {
        let (count, cap_reached) = {
            let mut unit = self.unit.lock();
            let Some(open) = unit.as_mut() else {
                return Ok(PersistenceUnitOutcome::NotOpen);
            };
            if let Some(height) = open.failed_height {
                *unit = None;
                self.note_gap(height);
                return Err(
                    crate::rpc_error::RpcError::internal_server_error().with_data(format!(
                        "application logs callback failed at height {height}"
                    )),
                );
            }
            let mut records = std::mem::take(&mut open.committed);
            records.append(&mut open.staged);
            let watermark = open.watermark;
            *unit = None;
            let count = records.len();
            let mut accepted = self.accepted.lock();
            accepted.push(records, watermark);
            let cap_reached =
                accepted.session_active && accepted.pending_bytes >= accepted.byte_cap;
            (count, cap_reached)
        };
        if cap_reached {
            // The records are already promoted, so a failure here is reported but
            // must not undo the unit: the next flush retries the same bytes.
            self.flush_accepted()?;
        }
        Ok(PersistenceUnitOutcome::Finished { records: count })
    }

    /// Discards every record staged since [`Self::begin_persistence_unit`].
    ///
    /// Records promoted by an earlier finished unit are preserved, because they
    /// belong to an already committed chain state.
    pub fn abort_persistence_unit(&self) -> PersistenceUnitOutcome {
        let mut unit = self.unit.lock();
        let Some(open) = unit.as_ref() else {
            return PersistenceUnitOutcome::NotOpen;
        };
        let discarded = open.committed.len() + open.staged.len();
        *unit = None;
        self.snapshot.lock().take();
        PersistenceUnitOutcome::Aborted { records: discarded }
    }

    /// Commits all accepted-pending records to the logs database.
    ///
    /// Returns how many records and bytes were written together with the block
    /// watermark those bytes cover. Zero pending records is not an error and
    /// performs no store work. The records are written through a single store
    /// batch, which is the same write path a per-block commit takes, so a caller
    /// that finished one unit per block still gets one logs write per block while
    /// a coalesced session gets one write for the whole checkpoint interval.
    ///
    /// Durability is completed by the caller: an import checkpoint calls
    /// [`Self::try_flush_durable`] right after this commit. The `0x43` cursor is
    /// written in the same store commit as the log records. The watermark moves
    /// in two stages — this commit parks it as *committed*, and only a successful
    /// durable flush promotes it to *durable*, which is the value
    /// [`Self::watermark`] reports. This method never forces a memtable flush,
    /// because a per-unit call must stay as cheap as the per-block commit it
    /// replaces.
    ///
    /// A failed commit returns the records to the pending set, so a retry writes
    /// the same bytes and the reported pending count keeps describing what is not
    /// yet durable.
    pub fn flush_accepted(&self) -> Result<AcceptedFlush, crate::rpc_error::RpcError> {
        let (records, bytes, watermark) = {
            let mut accepted = self.accepted.lock();
            if accepted.records.is_empty() {
                return Ok(AcceptedFlush::default());
            }
            let records = std::mem::take(&mut accepted.records);
            let bytes = std::mem::take(&mut accepted.pending_bytes);
            let watermark = accepted.pending_watermark.take();
            (records, bytes, watermark)
        };
        let count = u64::try_from(records.len()).unwrap_or(u64::MAX);

        if let Err(err) = self.write_accepted(&records, watermark) {
            self.restore_accepted(records, bytes, watermark);
            return Err(crate::rpc_error::RpcError::internal_server_error().with_data(err));
        }

        let mut accepted = self.accepted.lock();
        accepted.flushes = accepted.flushes.saturating_add(1);
        accepted.flushed_records = accepted.flushed_records.saturating_add(count);
        accepted.flushed_bytes = accepted.flushed_bytes.saturating_add(bytes);
        if watermark.is_some() {
            accepted.committed_watermark = watermark;
        }
        let committed_watermark = accepted.committed_watermark;
        Ok(AcceptedFlush {
            records: count,
            bytes,
            watermark: committed_watermark,
        })
    }

    /// Serializes the block and transaction application logs for `block` into
    /// raw `(key, value)` store entries without mutating service state or the
    /// backing store.
    ///
    /// Uses the exact same JSON serialization and key layout as the live
    /// `CommittingHandler`, allowing parallel offline replay workers to encode
    /// logs lock-free and hand them to an ordered committer.
    pub fn encode_block_logs(
        &self,
        block: &ExecutionBlock,
        application_executed_list: &[ApplicationExecuted],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        let track_height_index = self.retention_blocks().is_some();
        let mut records = Vec::with_capacity(
            1 + application_executed_list.len() + usize::from(track_height_index),
        );
        let block_hash = block.hash();
        let block_log = self.block_log_json(&block_hash, application_executed_list);
        let mut block_key = Vec::with_capacity(1 + 32);
        block_key.push(Self::PREFIX_BLOCK);
        block_key.extend_from_slice(block_hash.as_byte_slice());
        let block_bytes = Self::encode_log_payload(
            serde_json::to_vec(&block_log)
                .map_err(|err| format!("failed to serialize application block log: {err}"))?,
        );
        records.push((block_key, block_bytes));

        let mut tx_hashes = Vec::new();
        for exec in application_executed_list {
            let Some(tx) = exec.transaction.as_ref() else {
                continue;
            };
            let tx_hash = tx.hash();
            let tx_log = self.transaction_log_json(&tx_hash, exec);
            let mut tx_key = Vec::with_capacity(1 + 32);
            tx_key.push(Self::PREFIX_TX);
            tx_key.extend_from_slice(tx_hash.as_byte_slice());
            let tx_bytes = Self::encode_log_payload(
                serde_json::to_vec(&tx_log)
                    .map_err(|err| format!("failed to serialize application tx log: {err}"))?,
            );
            records.push((tx_key, tx_bytes));
            if track_height_index {
                tx_hashes.push(tx_hash);
            }
        }
        if track_height_index {
            records.push((
                Self::height_index_key(block.index()),
                Self::encode_height_index(&block_hash, &tx_hashes),
            ));
        }
        Ok(records)
    }

    /// Commits a pre-serialized batch of `(key, value)` log records in one
    /// store transaction and advances the committed watermark to `watermark`.
    pub fn commit_external_batch(
        &self,
        records: Vec<(Vec<u8>, Vec<u8>)>,
        watermark: (u32, UInt256),
    ) -> Result<u64, crate::rpc_error::RpcError> {
        if records.is_empty() {
            return Ok(0);
        }
        let count = u64::try_from(records.len()).unwrap_or(u64::MAX);
        let bytes: u64 = records
            .iter()
            .map(|(k, v)| u64::try_from(k.len().saturating_add(v.len())).unwrap_or(u64::MAX))
            .sum();
        let prune_cutoff = self
            .retention_blocks()
            .and_then(|window| watermark.0.checked_sub(window));

        let mut write = self.store.snapshot();
        with_exclusive_snapshot(&mut write, "application logs external batch", |snapshot| {
            for (key, value) in records {
                snapshot
                    .put(key, value)
                    .map_err(|err| format!("failed to write external application log: {err}"))?;
            }
            if let Some(cutoff) = prune_cutoff {
                Self::prune_entries_through_in_snapshot(snapshot, cutoff)?;
            }
            self.write_durable_cursor_in_snapshot(snapshot, watermark.0, &watermark.1)?;
            snapshot
                .try_commit()
                .map_err(|err| format!("application logs external batch commit failed: {err}"))
        })
        .map_err(|err| crate::rpc_error::RpcError::internal_server_error().with_data(err))?;

        let mut accepted = self.accepted.lock();
        accepted.flushes = accepted.flushes.saturating_add(1);
        accepted.flushed_records = accepted.flushed_records.saturating_add(count);
        accepted.flushed_bytes = accepted.flushed_bytes.saturating_add(bytes);
        accepted.committed_watermark = Some(watermark);
        self.record_indexed_height(watermark.0);
        Ok(count)
    }

    /// Writes one batch of accepted records through a single store commit.
    ///
    /// When `watermark` is present the `0x43` cursor is written in that same
    /// commit, matching the online [`Self::commit_batch`] path, so logs and
    /// cursor share fate if the process crashes before the later durable flush.
    fn write_accepted(
        &self,
        records: &[StagedLog],
        watermark: Option<(u32, UInt256)>,
    ) -> Result<(), String> {
        let prune_cutoff = self
            .retention_blocks()
            .and_then(|window| watermark.and_then(|(h, _)| h.checked_sub(window)));
        let mut write = self.store.snapshot();
        // The records stay owned by the pending set until the commit succeeds, so
        // the bytes are copied into the snapshot instead of being moved.
        with_exclusive_snapshot(&mut write, "application logs flush", |snapshot| {
            for record in records {
                snapshot
                    .put(record.key.clone(), record.value.clone())
                    .map_err(|err| format!("failed to write staged application log: {err}"))?;
            }
            if let Some(cutoff) = prune_cutoff {
                Self::prune_entries_through_in_snapshot(snapshot, cutoff)?;
            }
            if let Some((height, hash)) = watermark {
                self.write_durable_cursor_in_snapshot(snapshot, height, &hash)?;
            }
            snapshot
                .try_commit()
                .map_err(|err| format!("application logs flush failed: {err}"))
        })?;
        if let Some((height, _)) = watermark {
            self.record_indexed_height(height);
        }
        Ok(())
    }

    /// Returns records of a failed commit to the pending set.
    fn restore_accepted(
        &self,
        records: Vec<StagedLog>,
        bytes: u64,
        watermark: Option<(u32, UInt256)>,
    ) {
        let mut accepted = self.accepted.lock();
        accepted.pending_bytes = accepted.pending_bytes.saturating_add(bytes);
        let pending = std::mem::take(&mut accepted.records);
        accepted.records = records;
        accepted.records.extend(pending);
        if accepted.pending_watermark.is_none() {
            accepted.pending_watermark = watermark;
        }
    }

    /// Opens the import-scoped batching session.
    ///
    /// From this point on a finished persistence unit only *promotes* its records
    /// to the accepted-pending set; nothing reaches the logs database until a
    /// [`Self::flush_accepted`] call, which the importer issues at checkpoint
    /// boundaries. Online operation never opens a session, so its per-block
    /// commit stays exactly as it was.
    ///
    /// Opening a session resets the watermark and the flush counters, because
    /// they describe one import run.
    pub fn begin_import_session(&self) -> ImportSessionOutcome {
        let mut accepted = self.accepted.lock();
        if accepted.session_active {
            return ImportSessionOutcome::AlreadyOpen;
        }
        accepted.session_active = true;
        accepted.committed_watermark = None;
        accepted.durable_watermark = None;
        accepted.flushes = 0;
        accepted.flushed_records = 0;
        accepted.flushed_bytes = 0;
        ImportSessionOutcome::Started
    }

    /// Commits the records still pending and leaves batching mode.
    ///
    /// The counters and the watermark stay readable afterwards, so the importer
    /// can report and verify them once the session is closed.
    pub fn end_import_session(&self) -> Result<ImportSessionOutcome, crate::rpc_error::RpcError> {
        if !self.accepted.lock().session_active {
            return Ok(ImportSessionOutcome::NotOpen);
        }
        let flushed = self.flush_accepted()?;
        self.accepted.lock().session_active = false;
        Ok(ImportSessionOutcome::Ended {
            records: flushed.records,
            bytes: flushed.bytes,
        })
    }

    /// Returns whether this service is in import batching mode.
    pub fn import_session_active(&self) -> bool {
        self.accepted.lock().session_active
    }

    /// Sets the byte cap that triggers an automatic commit.
    ///
    /// A cap of zero commits after every finished unit, which reproduces the
    /// per-block write pattern of online operation.
    pub fn set_accepted_byte_cap(&self, bytes: u64) {
        self.accepted.lock().byte_cap = bytes;
    }

    /// Returns the highest block whose records are durable in the logs database.
    ///
    /// During an import session this is the in-memory `durable_watermark` only
    /// (`None` until a durable flush advances it). Import resume validation
    /// compares that against the chain height: a logs watermark behind the chain
    /// is what a crash between the two store flushes leaves.
    ///
    /// After the last import commit is durably flushed and the session closes,
    /// follow the persisted cursor again. The same process can continue syncing
    /// online without reopening the service.
    pub fn watermark(&self) -> Option<(u32, UInt256)> {
        let accepted = self.accepted.lock();
        // Closing a session can itself commit pending records. Do not certify
        // those bytes from the store until the fallible flush has succeeded.
        if accepted.session_active || accepted.committed_watermark != accepted.durable_watermark {
            return accepted.durable_watermark;
        }
        drop(accepted);
        self.load_store_watermark()
    }

    /// Returns the logs persistence telemetry of this import session.
    pub fn flush_telemetry(&self) -> LogsFlushTelemetry {
        let accepted = self.accepted.lock();
        LogsFlushTelemetry {
            flushes: accepted.flushes,
            records: accepted.flushed_records,
            bytes: accepted.flushed_bytes,
            pending_records: u64::try_from(accepted.records.len()).unwrap_or(u64::MAX),
            watermark: accepted.durable_watermark,
        }
    }

    /// Forces the committed logs to durable storage and advances the watermark
    /// they cover.
    ///
    /// Import may run under a relaxed durability profile (`CatchUp`), so a
    /// checkpoint must flush this store or a restart drops the logs. The flush is
    /// fallible for exactly that reason: [`Store::flush`] logs a backend error and
    /// returns, which cannot back a success report, so this method surfaces the
    /// error instead.
    ///
    /// Every commit writes the `0x43` cursor with its records. Only an active
    /// import checkpoint may rewrite it. Once the session closes, a shutdown
    /// flush must preserve any newer cursor written by online blocks.
    /// Promote the import watermark only after the backend confirms the flush.
    pub fn try_flush_durable(&self) -> Result<(), crate::rpc_error::RpcError> {
        if let Some(height) = self.gap_height() {
            self.persist_gap(height).map_err(|err| {
                crate::rpc_error::RpcError::internal_server_error().with_data(err)
            })?;
        }
        let (session_active, committed_watermark) = {
            let accepted = self.accepted.lock();
            (accepted.session_active, accepted.committed_watermark)
        };
        if session_active && let Some(watermark) = committed_watermark {
            self.persist_durable_cursor(watermark.0, &watermark.1)
                .map_err(|err| {
                    crate::rpc_error::RpcError::internal_server_error().with_data(err)
                })?;
        }
        self.store.try_flush_durable().map_err(|err| {
            crate::rpc_error::RpcError::internal_server_error()
                .with_data(format!("application logs durable flush failed: {err}"))
        })?;
        let mut accepted = self.accepted.lock();
        if let Some(watermark) = committed_watermark {
            let should_advance = accepted
                .durable_watermark
                .is_none_or(|existing| watermark.0 >= existing.0);
            if accepted.committed_watermark == Some(watermark) && should_advance {
                accepted.durable_watermark = Some(watermark);
            }
        }
        Ok(())
    }

    fn persist_durable_cursor(&self, height: u32, block_hash: &UInt256) -> Result<(), String> {
        let mut write = self.store.snapshot();
        with_exclusive_snapshot(&mut write, "application logs durable cursor", |snapshot| {
            self.write_durable_cursor_in_snapshot(snapshot, height, block_hash)?;
            snapshot
                .try_commit()
                .map_err(|err| format!("application logs durable cursor commit failed: {err}"))
        })
    }

    /// Flushes the logs to durable storage, best effort.
    ///
    /// Startup and the offline rewrite paths only want the bytes written before
    /// the process moves on, so they log a backend failure instead of aborting a
    /// node. The import checkpoint must fail closed and therefore calls
    /// [`Self::try_flush_durable`] directly.
    pub fn flush(&self) {
        if let Err(err) = self.try_flush_durable() {
            warn!(target: "neo", error = %err, "best-effort application logs flush failed");
        }
    }

    /// Rewrites OnPersist and PostPersist `vmstate` values that were stored as
    /// the engine's initial `BREAK`. Those triggers run outside the VM loop and
    /// C# records a successful one as `HALT`. Committed blocks only reach this
    /// store when native persist succeeded, so `BREAK` there is that initial
    /// state, not a breakpoint.
    pub fn rewrite_native_persist_break_to_halt(&self) -> Result<u64, crate::rpc_error::RpcError> {
        self.rewrite_stored_logs(&[Self::PREFIX_BLOCK], promote_native_persist_vmstate)
            .map_err(|err| crate::rpc_error::RpcError::internal_server_error().with_data(err))
    }

    /// Rewrites stored fault exception text so it matches the C# application log.
    ///
    /// Gas exhaustion becomes `Insufficient GAS.`, a trailing VM diagnostic
    /// suffix is removed, and a missing-method fault drops the Rust
    /// `System.Contract.Call` wrapper. See `csharp_fault_exception_message`.
    pub fn rewrite_fault_exception_messages(&self) -> Result<u64, crate::rpc_error::RpcError> {
        self.rewrite_stored_logs(
            &[Self::PREFIX_BLOCK, Self::PREFIX_TX],
            normalize_stored_fault_exceptions,
        )
        .map_err(|err| crate::rpc_error::RpcError::internal_server_error().with_data(err))
    }

    /// Rewrites every stored log under `prefixes` that `rewrite` changes in
    /// bounded pages; returns how many logs changed.
    fn rewrite_stored_logs(
        &self,
        prefixes: &[u8],
        rewrite: impl Fn(&mut Value) -> bool,
    ) -> Result<u64, String> {
        use neo_storage::types::SeekDirection;

        const REWRITE_PAGE_SIZE: usize = 1024;
        let mut total_changed = 0u64;

        for &prefix in prefixes {
            let prefix_slice = [prefix];
            let mut cursor: Option<Vec<u8>> = None;
            loop {
                let page = {
                    let read = self.store.snapshot();
                    read.seek_limited_bytes(
                        Some(&prefix_slice),
                        cursor.as_deref(),
                        SeekDirection::Forward,
                        REWRITE_PAGE_SIZE,
                    )
                };
                if page.is_empty() {
                    break;
                }
                let page_len = page.len();
                cursor = page.last().map(|(key, _)| key.clone());

                let mut updates: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                for (key, raw) in page {
                    let Some(mut value) = Self::decode_log_payload(&raw) else {
                        continue;
                    };
                    if !rewrite(&mut value) {
                        continue;
                    }
                    let bytes =
                        Self::encode_log_payload(serde_json::to_vec(&value).map_err(|err| {
                            format!("failed to serialize rewritten application log: {err}")
                        })?);
                    updates.push((key, bytes));
                }

                if !updates.is_empty() {
                    let mut write = self.store.snapshot();
                    let batch_changed = with_exclusive_snapshot(
                        &mut write,
                        "application logs rewrite",
                        |snapshot| {
                            let mut changed = 0u64;
                            for (key, bytes) in updates {
                                snapshot.put(key, bytes).map_err(|err| {
                                    format!("failed to rewrite application log: {err}")
                                })?;
                                changed += 1;
                            }
                            snapshot
                                .try_commit()
                                .map_err(|err| format!("application logs rewrite failed: {err}"))?;
                            Ok(changed)
                        },
                    )?;
                    total_changed += batch_changed;
                }

                if page_len < REWRITE_PAGE_SIZE {
                    break;
                }
            }
        }
        Ok(total_changed)
    }

    fn discard_staged_batch(&self, height: u32) {
        {
            let mut unit = self.unit.lock();
            if let Some(open) = unit.as_mut() {
                open.staged.clear();
                open.failed_height.get_or_insert(height);
                return;
            }
        }
        let _ = self.snapshot.lock().take();
        self.failed_staging
            .store(u64::from(height) + 1, Ordering::Release);
    }

    fn commit_batch(&self) -> Result<(), String> {
        {
            let mut unit = self.unit.lock();
            if let Some(open) = unit.as_mut() {
                // Inside a unit the committed callback only promotes this block's
                // records. `finish` moves them out and `abort` drops them, so no
                // records reach the database before the chain commit is known.
                let staged = std::mem::take(&mut open.staged);
                open.committed.extend(staged);
                return Ok(());
            }
        }
        // Take the snapshot out of `self.snapshot` so its MDBX MVCC read
        // transaction is dropped immediately after commit instead of staying
        // pinned across the entire inter-block interval.
        let staged = self.snapshot.lock().take();
        match staged {
            Some((mut snapshot, watermark)) => {
                let gap = self.gap_height();
                let prune_cutoff = self
                    .retention_blocks()
                    .and_then(|window| watermark.and_then(|(h, _)| h.checked_sub(window)));
                with_exclusive_snapshot(&mut snapshot, "application logs commit", |snap| {
                    if let Some(missing) = gap {
                        Self::write_gap(snap, missing)?;
                    } else if let Some((height, hash)) = watermark {
                        self.write_durable_cursor_in_snapshot(snap, height, &hash)?;
                    }
                    if let Some(cutoff) = prune_cutoff {
                        Self::prune_entries_through_in_snapshot(snap, cutoff)?;
                    }
                    snap.try_commit()
                        .map_err(|err| format!("application logs commit failed: {err}"))
                })?;
                if gap.is_none()
                    && let Some((height, _)) = watermark
                {
                    self.record_indexed_height(height);
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn handle_panic(&self, payload: Box<dyn Any + Send>, phase: &'static str) {
        self.error_count.fetch_add(1, Ordering::Relaxed);
        error!(
            target: "neo::application_logs",
            phase,
            error = panic_message(payload.as_ref(), "unknown panic payload"),
            "application logs handler panicked"
        );
        self.settings
            .exception_policy
            .apply(|| self.disabled.store(true, Ordering::SeqCst));
    }

    fn handle_error(&self, err: &str, phase: &'static str) {
        self.error_count.fetch_add(1, Ordering::Relaxed);
        error!(
            target: "neo::application_logs",
            phase,
            error = err,
            "application logs handler failed"
        );
        self.settings
            .exception_policy
            .apply(|| self.disabled.store(true, Ordering::SeqCst));
    }

    /// Records which block the open unit (or online snapshot) is about to write
    /// records for.
    ///
    /// The boundary is what makes a commit report a durable height. In online
    /// mode it also seeds the durable cursor written on the matching commit.
    fn note_block_boundary(&self, height: u32, hash: UInt256) {
        let mut unit = self.unit.lock();
        if let Some(open) = unit.as_mut() {
            open.watermark = Some((height, hash));
            return;
        }
        drop(unit);
        if let Some((_, online_watermark)) = self.snapshot.lock().as_mut() {
            *online_watermark = Some((height, hash));
        }
    }

    fn write_raw_record(&self, key: Vec<u8>, bytes: Vec<u8>) -> Result<(), String> {
        {
            let mut unit = self.unit.lock();
            if let Some(open) = unit.as_mut() {
                open.staged.push(StagedLog { key, value: bytes });
                return Ok(());
            }
        }

        let mut guard = self.snapshot.lock();
        let Some((snapshot_arc, _)) = guard.as_mut() else {
            return Ok(());
        };
        with_exclusive_snapshot(snapshot_arc, "application logs write", |snapshot| {
            snapshot
                .put(key, bytes)
                .map_err(|err| format!("failed to write application log to storage: {err}"))
        })
    }

    fn write_log(&self, prefix: u8, hash: &UInt256, value: Value) -> Result<(), String> {
        let mut key = Vec::with_capacity(1 + 32);
        key.push(prefix);
        key.extend_from_slice(hash.as_byte_slice());
        let bytes = Self::encode_log_payload(
            serde_json::to_vec(&value)
                .map_err(|err| format!("failed to serialize application log: {err}"))?,
        );
        self.write_raw_record(key, bytes)
    }

    fn write_height_index(
        &self,
        height: u32,
        block_hash: &UInt256,
        tx_hashes: &[UInt256],
    ) -> Result<(), String> {
        self.write_raw_record(
            Self::height_index_key(height),
            Self::encode_height_index(block_hash, tx_hashes),
        )
    }

    fn read_log(&self, prefix: u8, hash: &UInt256) -> Option<Value> {
        let mut key = Vec::with_capacity(1 + 32);
        key.push(prefix);
        key.extend_from_slice(hash.as_byte_slice());
        let snapshot = self.store.snapshot();
        let raw = snapshot.try_get(&key)?;
        Self::decode_log_payload(&raw)
    }

    fn block_log_json(&self, block_hash: &UInt256, executions: &[ApplicationExecuted]) -> Value {
        let block_executions = executions
            .iter()
            .filter(|exec| exec.transaction.is_none())
            .map(|exec| self.execution_to_json(exec, false))
            .collect::<Vec<_>>();
        let mut obj = Map::new();
        obj.insert(
            "blockhash".to_string(),
            Value::String(block_hash.to_string()),
        );
        obj.insert("executions".to_string(), Value::Array(block_executions));
        Value::Object(obj)
    }

    fn transaction_log_json(&self, tx_hash: &UInt256, exec: &ApplicationExecuted) -> Value {
        let mut obj = Map::new();
        obj.insert("txid".to_string(), Value::String(tx_hash.to_string()));
        obj.insert(
            "executions".to_string(),
            Value::Array(vec![self.execution_to_json(exec, true)]),
        );
        Value::Object(obj)
    }

    const MAX_APPLICATION_LOG_JSON_BYTES: usize = 2 * 1024 * 1024;

    /// Older records spent one budget on the stack followed by notifications,
    /// without recording a missing suffix. At the exact limit even a complete
    /// legacy array is indistinguishable from a prefix. Require a replay.
    pub(crate) fn notifications_truncated(execution: &Value) -> bool {
        if let Some(flag) = execution.get("notifications_truncated") {
            return flag.as_bool() != Some(false);
        }
        let mut remaining = Self::MAX_APPLICATION_LOG_JSON_BYTES;
        for key in ["stack", "notifications"] {
            if let Some(items) = execution[key].as_array() {
                for item in items {
                    remaining = remaining.saturating_sub(estimated_json_len(item).max(1));
                    if remaining == 0 {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn execution_to_json(&self, exec: &ApplicationExecuted, include_exception: bool) -> Value {
        let mut remaining_budget = Self::MAX_APPLICATION_LOG_JSON_BYTES;
        let mut trigger = Map::new();
        trigger.insert(
            "trigger".to_string(),
            Value::String(trigger_to_string(exec.trigger).to_string()),
        );
        trigger.insert(
            "vmstate".to_string(),
            Value::String(vm_state_to_string(exec.vm_state).to_string()),
        );
        trigger.insert(
            "gasconsumed".to_string(),
            Value::String(exec.gas_consumed.to_string()),
        );

        // Preserve event order and notification indexes before spending the
        // remaining execution budget on diagnostic return values.
        let mut notifications = Vec::new();
        for event in &exec.notifications {
            if remaining_budget == 0 {
                break;
            }
            let rendered =
                notification_to_json(event, remaining_budget.min(usize::from(u16::MAX) * 4));
            let cost = estimated_json_len(&rendered).max(1);
            remaining_budget = remaining_budget.saturating_sub(cost);
            notifications.push(rendered);
        }

        let mut exception = include_exception.then(|| exec.exception.clone()).flatten();
        let mut stack = Vec::new();
        for item in &exec.stack {
            if remaining_budget == 0 {
                stack.push(Value::String(
                    "error: application log budget exceeded".to_string(),
                ));
                break;
            }
            let rendered = stack_item_rpc_json(item, Some(self.settings.max_stack_size))
                .unwrap_or_else(|err| Value::String(format!("error: {err}")));
            let cost = estimated_json_len(&rendered).max(1);
            remaining_budget = remaining_budget.saturating_sub(cost);
            stack.push(rendered);
        }
        trigger.insert("stack".to_string(), Value::Array(stack));
        if let Some(message) = exception.as_mut() {
            let normalized = csharp_fault_exception_message(message);
            if normalized != *message {
                *message = normalized;
            }
        }

        if include_exception || exception.is_some() {
            trigger.insert(
                "exception".to_string(),
                exception.map_or(Value::Null, Value::String),
            );
        }

        // Keep the normal receipt shape. A depleted budget needs an explicit
        // true or false to distinguish a truncated list from a trimmed stack.
        if remaining_budget == 0 {
            trigger.insert(
                "notifications_truncated".to_string(),
                Value::Bool(notifications.len() != exec.notifications.len()),
            );
        }
        trigger.insert("notifications".to_string(), Value::Array(notifications));

        if self.settings.debug {
            let mut logs = Vec::new();
            for log in &exec.logs {
                if remaining_budget == 0 {
                    break;
                }
                let mut obj = Map::new();
                obj.insert(
                    "contract".to_string(),
                    Value::String(log.script_hash.to_string()),
                );
                obj.insert("message".to_string(), Value::String(log.message.clone()));
                remaining_budget =
                    remaining_budget.saturating_sub(log.message.len().saturating_add(64));
                logs.push(Value::Object(obj));
            }
            trigger.insert("logs".to_string(), Value::Array(logs));
        }

        Value::Object(trigger)
    }
}

/// Zero-allocation recursive upper-bound byte estimate for a rendered JSON value.
fn estimated_json_len(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(_) => 16,
        Value::String(s) => s.len().saturating_add(2),
        Value::Array(items) => items.iter().fold(2usize, |acc, item| {
            acc.saturating_add(estimated_json_len(item) + 1)
        }),
        Value::Object(map) => map.iter().fold(2usize, |acc, (k, v)| {
            acc.saturating_add(k.len().saturating_add(4))
                .saturating_add(estimated_json_len(v))
        }),
    }
}
