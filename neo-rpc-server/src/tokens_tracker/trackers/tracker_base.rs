//! Shared base for token trackers.
//!
//! Provides common functionality for NEP-11 and NEP-17 trackers including
//! database operations and transfer record extraction.

use super::token_balance::TokenBalance;
use super::token_transfer::TokenTransfer;
use super::token_transfer_key::TokenTransferKey;
use neo_execution::application_engine::ApplicationEngine;
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::native::contract_management::ContractManagement;
use neo_primitives::CallFlags;
use neo_primitives::TriggerType;
use neo_primitives::UInt160;
use neo_primitives::UInt256;
use neo_primitives::Verifiable;
use neo_primitives::codec::{Serializable, SerializableExtensions as SerializableExt};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use neo_protocol::payloads::Transaction;
use neo_storage::persistence::{
    PersistenceDataCache, ReadOnlyStoreGeneric, SeekDirection, Store, StoreSnapshot,
    commit_snapshot, with_exclusive_snapshot,
};

/// Internal height-index prefix (`[0xfb, height_be(4), tracker_tag(1)]`) written
/// only when `retention_blocks` is enabled so aged transfer history entries can
/// be pruned in O(expired) time without touching live account balances.
const TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX: u8 = 0xfb;
use neo_system::NeoSystem;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_vm::StackItem;
use neo_vm::VmState;
use num_bigint::BigInt;
use std::sync::Arc;

/// Transfer record extracted from a `Transfer` notification.
#[derive(Debug, Clone, PartialEq)]
pub struct TransferRecord {
    /// Contract script hash (asset).
    pub asset: UInt160,
    /// Sender address (zero for mint).
    pub from: UInt160,
    /// Recipient address (zero for burn).
    pub to: UInt160,
    /// Token ID for NEP-11 transfers.
    pub token_id: Option<Vec<u8>>,
    /// Transfer amount.
    pub amount: BigInt,
}

/// One `System.Contract.Call` to run through [`TrackerBase::call_contract`].
#[derive(Debug)]
pub struct ContractCall<'a> {
    /// Method to call on the asset contract.
    pub method: &'a str,
    /// Arguments in call order, already serialized as byte strings.
    pub args: Vec<Vec<u8>>,
}

/// Common view over transfer-key types (TokenTransferKey, Nep17TransferKey, Nep11TransferKey).
pub trait TokenTransferKeyView {
    /// Returns the user's script hash.
    fn user_script_hash(&self) -> &UInt160;
    /// Returns the timestamp in milliseconds.
    fn timestamp_ms(&self) -> u64;
    /// Returns the asset's script hash.
    fn asset_script_hash(&self) -> &UInt160;
    /// Returns the notification index within the block.
    fn block_xfer_notification_index(&self) -> u32;
}

impl<T> TokenTransferKeyView for T
where
    T: AsRef<TokenTransferKey>,
{
    fn user_script_hash(&self) -> &UInt160 {
        &self.as_ref().user_script_hash
    }

    fn timestamp_ms(&self) -> u64 {
        self.as_ref().timestamp_ms
    }

    fn asset_script_hash(&self) -> &UInt160 {
        &self.as_ref().asset_script_hash
    }

    fn block_xfer_notification_index(&self) -> u32 {
        self.as_ref().block_xfer_notification_index
    }
}

/// Trait implemented by NEP-11/NEP-17 trackers.
///
/// The batch lifecycle - starting a block, resetting and committing the
/// batch - is owned by the tracker's [`TrackerBase`]; a tracker only says how
/// to reach that base and what the notifications of a block mean for its
/// standard.
pub trait Tracker: Send + Sync {
    /// Returns the tracker's name for logging.
    fn track_name(&self) -> &str;

    /// Returns the shared tracker state for writing.
    fn base_mut(&mut self) -> &mut TrackerBase;

    /// Indexes the token notifications of `executed_list` that were emitted
    /// against `snapshot`. Called once per persisted block, after
    /// [`TrackerBase::begin_block`] has made that block current.
    fn index_block(
        &mut self,
        block: Option<&Block>,
        snapshot: &PersistenceDataCache,
        executed_list: &[ApplicationExecuted],
    );

    /// Called when a block is being persisted.
    fn on_persist(
        &mut self,
        block: &Block,
        snapshot: &PersistenceDataCache,
        executed_list: &[ApplicationExecuted],
    ) {
        self.base_mut().begin_block(block);
        self.index_block(Some(block), snapshot, executed_list);
        self.base_mut().finalize_block_retention();
    }

    /// Resets the current batch (starts a new snapshot).
    fn reset_batch(&mut self) {
        self.base_mut().reset_batch();
    }

    /// Commits the current batch to the database.
    fn commit(&mut self) -> Result<(), String> {
        self.base_mut().commit().map_err(|e| e.to_string())
    }
}

/// Base tracker state shared by NEP-11 and NEP-17 trackers.
pub struct TrackerBase {
    /// Whether to track transfer history.
    pub should_track_history: bool,
    /// Maximum results for queries.
    pub max_results: u32,
    /// Database store.
    pub db: Arc<dyn Store>,
    /// Current snapshot for batch operations.
    snapshot: Option<Arc<dyn StoreSnapshot>>,
    /// Reference to the Neo system.
    pub neo_system: Arc<NeoSystem>,
    /// Index of the block being indexed by the current batch.
    current_height: u32,
    /// Hash of the block being indexed by the current batch.
    current_block_hash: UInt256,
    /// Timestamp (ms) of the block being indexed by the current batch.
    current_timestamp_ms: u64,
    /// Whether `begin_block` has been called at least once.
    has_current_block: bool,
    /// Optional sliding window of recent blocks to retain transfer history.
    pub retention_blocks: Option<u32>,
    /// Per-tracker tag (`0xe9` for NEP-17, `0xf9` for NEP-11) partitioning
    /// height-index keys when multiple trackers share a store.
    tracker_tag: u8,
    /// Transfer keys written during the current block (populated only when
    /// `retention_blocks.is_some()`).
    recorded_history_keys: Vec<Vec<u8>>,
}

impl std::fmt::Debug for TrackerBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackerBase")
            .field("should_track_history", &self.should_track_history)
            .field("max_results", &self.max_results)
            .field("has_snapshot", &self.snapshot.is_some())
            .field("has_current_block", &self.has_current_block)
            .finish_non_exhaustive()
    }
}

impl TrackerBase {
    /// Creates a new TrackerBase.
    pub fn new(
        db: Arc<dyn Store>,
        max_results: u32,
        should_track_history: bool,
        neo_system: Arc<NeoSystem>,
    ) -> Self {
        Self {
            should_track_history,
            max_results,
            db,
            snapshot: None,
            neo_system,
            current_height: 0,
            current_block_hash: UInt256::zero(),
            current_timestamp_ms: 0,
            has_current_block: false,
            retention_blocks: None,
            tracker_tag: 0,
            recorded_history_keys: Vec::new(),
        }
    }

    /// Enables sliding-window transfer history retention for this tracker.
    #[must_use]
    pub fn with_retention_blocks(
        mut self,
        retention_blocks: Option<u32>,
        tracker_tag: u8,
    ) -> Self {
        self.retention_blocks = retention_blocks.filter(|&w| w > 0);
        self.tracker_tag = tracker_tag;
        self
    }

    /// Starts indexing `block` without cloning the block payload.
    pub fn begin_block(&mut self, block: &Block) {
        self.current_height = block.index();
        self.current_block_hash = block.hash();
        self.current_timestamp_ms = block.header.timestamp();
        self.has_current_block = true;
        self.recorded_history_keys.clear();
    }

    fn history_index_key(height: u32, tag: u8) -> Vec<u8> {
        let mut key = Vec::with_capacity(6);
        key.push(TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX);
        key.extend_from_slice(&height.to_be_bytes());
        key.push(tag);
        key
    }

    fn encode_key_list(keys: &[Vec<u8>]) -> Vec<u8> {
        let total: usize = keys.iter().map(|k| 4 + k.len()).sum();
        let mut out = Vec::with_capacity(total);
        for key in keys {
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key);
        }
        out
    }

    fn decode_key_list(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 4 <= bytes.len() {
            let len = u32::from_le_bytes([
                bytes[pos],
                bytes[pos + 1],
                bytes[pos + 2],
                bytes[pos + 3],
            ]) as usize;
            pos += 4;
            if pos + len > bytes.len() {
                break;
            }
            out.push(bytes[pos..pos + len].to_vec());
            pos += len;
        }
        out
    }

    /// Persists the current block's transfer-history height index (if any) and
    /// prunes expired transfer history entries older than `current_height - retention_blocks`.
    /// Account balance records are never touched.
    pub fn finalize_block_retention(&mut self) {
        let Some(window) = self.retention_blocks else {
            return;
        };
        if !self.should_track_history || !self.has_current_block {
            self.recorded_history_keys.clear();
            return;
        }
        let Some(snapshot_arc) = self.snapshot.as_mut() else {
            self.recorded_history_keys.clear();
            return;
        };

        let tag = self.tracker_tag;
        let current_height = self.current_height;
        let recorded = std::mem::take(&mut self.recorded_history_keys);

        let mut to_delete: Vec<Vec<u8>> = Vec::new();
        if current_height >= window {
            let cutoff = current_height - window;
            let read_snap = self.db.snapshot();
            let prefix = vec![TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX];
            for (idx_key, idx_val) in ReadOnlyStoreGeneric::<Vec<u8>, Vec<u8>>::find(
                read_snap.as_ref(),
                Some(&prefix),
                SeekDirection::Forward,
            ) {
                if idx_key.len() != 6 || idx_key[0] != TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX {
                    break;
                }
                let height = u32::from_be_bytes([idx_key[1], idx_key[2], idx_key[3], idx_key[4]]);
                if height > cutoff {
                    break;
                }
                if idx_key[5] != tag {
                    continue;
                }
                to_delete.extend(Self::decode_key_list(&idx_val));
                to_delete.push(idx_key);
            }
        }

        if recorded.is_empty() && to_delete.is_empty() {
            return;
        }

        let _ = with_exclusive_snapshot(snapshot_arc, "tokens tracker retention", |snapshot| {
            if !recorded.is_empty() {
                let idx_key = Self::history_index_key(current_height, tag);
                let idx_val = Self::encode_key_list(&recorded);
                snapshot
                    .put(idx_key, idx_val)
                    .map_err(|e| format!("history index put failed: {e}"))?;
            }
            for key in to_delete {
                snapshot
                    .delete(key)
                    .map_err(|e| format!("history prune delete failed: {e}"))?;
            }
            Ok(())
        });
    }

    /// Index of the block being indexed, or `0` before the first one.
    pub fn current_height(&self) -> u32 {
        self.current_height
    }

    /// Returns whether an uncommitted batch snapshot is currently open.
    pub fn has_open_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }

    /// Wraps `balance` as the stored value of a token account, stamped with the
    /// block being indexed.
    pub fn token_balance(&self, balance: BigInt) -> TokenBalance {
        TokenBalance {
            balance,
            last_updated_block: self.current_height(),
        }
    }

    /// Resets the batch by creating a new snapshot.
    pub fn reset_batch(&mut self) {
        self.snapshot = Some(self.db.snapshot());
    }

    /// Commits the current snapshot to the database and clears it.
    pub fn commit(&mut self) -> Result<(), crate::rpc_error::RpcError> {
        match self.snapshot.take() {
            Some(mut snapshot) => commit_snapshot(&mut snapshot, "snapshot commit")
                .map_err(|e| crate::rpc_error::RpcError::internal_server_error().with_data(e)),
            None => Ok(()),
        }
    }

    fn key<K: Serializable>(prefix: u8, key: &K) -> Result<Vec<u8>, String> {
        let mut buffer = Vec::with_capacity(key.size() + 1);
        buffer.push(prefix);
        buffer.extend_from_slice(&key.to_array().map_err(|e| e.to_string())?);
        Ok(buffer)
    }

    /// Stores a key-value pair with the given prefix.
    pub fn put<K: Serializable, V: Serializable>(
        &mut self,
        prefix: u8,
        key: &K,
        value: &V,
    ) -> Result<(), crate::rpc_error::RpcError> {
        let Some(snapshot_arc) = self.snapshot.as_mut() else {
            return Ok(());
        };
        with_exclusive_snapshot(snapshot_arc, "storage put", |snapshot| {
            let key_bytes = Self::key(prefix, key)?;
            let value_bytes = value.to_array().map_err(|e| e.to_string())?;
            snapshot
                .put(key_bytes, value_bytes)
                .map_err(|e| format!("storage put failed: {e}"))
        })
        .map_err(|e| crate::rpc_error::RpcError::internal_server_error().with_data(e))
    }

    /// Deletes a key with the given prefix.
    pub fn delete<K: Serializable>(
        &mut self,
        prefix: u8,
        key: &K,
    ) -> Result<(), crate::rpc_error::RpcError> {
        let Some(snapshot_arc) = self.snapshot.as_mut() else {
            return Ok(());
        };
        with_exclusive_snapshot(snapshot_arc, "storage delete", |snapshot| {
            let key_bytes = Self::key(prefix, key)?;
            snapshot
                .delete(key_bytes)
                .map_err(|e| format!("storage delete failed: {e}"))
        })
        .map_err(|e| crate::rpc_error::RpcError::internal_server_error().with_data(e))
    }

    /// Builds the script that makes every call in `calls` against `asset`.
    ///
    /// Each call is emitted as its packed arguments, the call flags, the method
    /// name, the target contract and `System.Contract.Call`, one after another,
    /// so a single execution answers all of them in order. Returns `None` when a
    /// syscall cannot be encoded.
    pub fn call_script(asset: &UInt160, calls: &[ContractCall<'_>]) -> Option<Vec<u8>> {
        let mut builder = ScriptBuilder::new();
        for call in calls {
            for arg in call.args.iter().rev() {
                builder.emit_push(arg);
            }
            builder.emit_push_int(call.args.len() as i64);
            builder.emit_opcode(OpCode::PACK);
            builder.emit_push_int(CallFlags::READ_ONLY.bits() as i64);
            builder.emit_push(call.method.as_bytes());
            builder.emit_push(asset.as_byte_slice());
            builder.emit_syscall("System.Contract.Call").ok()?;
        }
        Some(builder.to_array())
    }

    /// Runs `calls` against `asset` and returns the engine holding the answers.
    ///
    /// Both trackers keep balances current by re-executing `balanceOf` on the
    /// token contract. Building the script and treating a failed call as no
    /// answer at all is the same work for both of them; only the method, its
    /// arguments, the gas budget and how many answers to expect differ per
    /// standard. Taking a list of calls is what lets NEP-11 ask for the sender
    /// and the recipient in one script and still pay for a single engine setup
    /// per transfer.
    ///
    /// The answers sit on the result stack in call order — the first call's
    /// answer deepest — and stay unread; which of them means what belongs to the
    /// caller, as does the reporting of a `None`.
    pub fn call_contract(
        &self,
        snapshot: &PersistenceDataCache,
        block: Option<&Block>,
        asset: UInt160,
        gas_limit: i64,
        calls: &[ContractCall<'_>],
    ) -> Option<ApplicationEngine> {
        let script = Self::call_script(&asset, calls)?;
        Self::run_script(
            snapshot,
            block,
            self.neo_system.settings(),
            gas_limit,
            &script,
            None,
        )
        .ok()
    }

    /// Executes `script` against `snapshot` in an application-trigger engine
    /// over `block`, with every native service available.
    ///
    /// Returns an `Err` if engine setup or execution faults.
    pub fn run_script(
        snapshot: &PersistenceDataCache,
        block: Option<&Block>,
        settings: &ProtocolSettings,
        gas: i64,
        script: &[u8],
        script_hash: Option<UInt160>,
    ) -> Result<ApplicationEngine, crate::rpc_error::RpcError> {
        Self::run_script_inner(snapshot, block, settings, gas, script, script_hash, false)
            .map_err(|e| crate::rpc_error::RpcError::internal_server_error().with_data(e))
    }

    /// Executes `script` against `snapshot`, returning a `FAULT`ed engine
    /// instead of turning `VMState::FAULT` into `Err`.
    pub fn run_script_allow_fault(
        snapshot: &PersistenceDataCache,
        block: Option<&Block>,
        settings: &ProtocolSettings,
        gas: i64,
        script: &[u8],
        script_hash: Option<UInt160>,
    ) -> Result<ApplicationEngine, crate::rpc_error::RpcError> {
        Self::run_script_inner(snapshot, block, settings, gas, script, script_hash, true)
            .map_err(|e| crate::rpc_error::RpcError::internal_server_error().with_data(e))
    }

    fn run_script_inner(
        snapshot: &PersistenceDataCache,
        block: Option<&Block>,
        settings: &ProtocolSettings,
        gas: i64,
        script: &[u8],
        script_hash: Option<UInt160>,
        allow_fault: bool,
    ) -> Result<ApplicationEngine, String> {
        let mut engine = ApplicationEngine::new(
            TriggerType::Application,
            None,
            Arc::new(snapshot.clone()),
            block.cloned(),
            settings.clone(),
            gas,
            None,
            neo_execution::native::composition::default_native_services(),
        )
        .map_err(|error| error.to_string())?;
        engine
            .load_script(script.to_vec(), CallFlags::ALL, script_hash)
            .map_err(|error| error.to_string())?;
        engine.set_execution_deadline(Some(
            std::time::Instant::now() + crate::session::DEFAULT_RPC_VM_TIMEOUT,
        ));
        if allow_fault {
            let _ = engine.execute_allow_fault();
        } else {
            engine.execute().map_err(|error| error.to_string())?;
        }
        Ok(engine)
    }

    /// Extracts a transfer record from a `Transfer` notification payload.
    pub fn get_transfer_record(
        asset: &UInt160,
        state_items: &[StackItem],
    ) -> Option<TransferRecord> {
        if state_items.len() < 3 {
            return None;
        }

        let from_item = &state_items[0];
        let to_item = &state_items[1];
        let amount_item = &state_items[2];

        if !from_item.is_null() && !matches!(from_item, StackItem::ByteString(_)) {
            return None;
        }
        if !to_item.is_null() && !matches!(to_item, StackItem::ByteString(_)) {
            return None;
        }
        if !matches!(
            amount_item,
            StackItem::ByteString(_) | StackItem::Integer(_)
        ) {
            return None;
        }

        let from_bytes = if from_item.is_null() {
            None
        } else {
            Some(from_item.as_bytes().ok()?)
        };
        if let Some(ref bytes) = from_bytes
            && bytes.len() != 20
        {
            return None;
        }

        let to_bytes = if to_item.is_null() {
            None
        } else {
            Some(to_item.as_bytes().ok()?)
        };
        if let Some(ref bytes) = to_bytes
            && bytes.len() != 20
        {
            return None;
        }

        if from_bytes.is_none() && to_bytes.is_none() {
            return None;
        }

        let from = from_bytes
            .as_ref()
            .and_then(|b| UInt160::from_bytes(b).ok())
            .unwrap_or_else(UInt160::zero);
        let to = to_bytes
            .as_ref()
            .and_then(|b| UInt160::from_bytes(b).ok())
            .unwrap_or_else(UInt160::zero);

        let amount = amount_item.as_integer().ok()?;

        let token_id = if state_items.len() == 4 {
            match &state_items[3] {
                StackItem::ByteString(bytes) if bytes.len() <= 64 => Some(bytes.to_vec()),
                _ => return None,
            }
        } else {
            None
        };

        Some(TransferRecord {
            asset: *asset,
            from,
            to,
            token_id,
            amount,
        })
    }

    /// Visits every transfer notification in `executed_list` that belongs to a
    /// contract advertising `standard`.
    ///
    /// Both trackers walk the same gauntlet before they can use a record — skip
    /// faulted executions, keep `Transfer` events carrying exactly
    /// `expected_state_items` arguments, resolve the emitting contract, check its
    /// manifest — and only diverge on what the record means. The gauntlet lives
    /// here so the two trackers cannot drift apart.
    ///
    /// `visit` receives the record, the transaction that emitted it (absent for
    /// block-level notifications) and the running notification index.
    pub fn for_each_transfer(
        snapshot: &PersistenceDataCache,
        executed_list: &[ApplicationExecuted],
        standard: &str,
        expected_state_items: usize,
        mut visit: impl FnMut(&TransferRecord, Option<&Arc<dyn Verifiable>>, &mut u32),
    ) {
        let mut transfer_index: u32 = 0;
        for app in executed_list {
            if app.vm_state.contains(VmState::FAULT) {
                continue;
            }
            for notify in &app.notifications {
                if notify.event_name != "Transfer" || notify.state.len() != expected_state_items {
                    continue;
                }

                let Ok(Some(contract)) =
                    ContractManagement::get_contract_from_snapshot(snapshot, &notify.script_hash)
                else {
                    continue;
                };

                if !contract.manifest.supports_standard(standard) {
                    continue;
                }

                let Some(record) = Self::get_transfer_record(&notify.script_hash, &notify.state)
                else {
                    continue;
                };

                visit(
                    &record,
                    notify.script_container.as_ref(),
                    &mut transfer_index,
                );
            }
        }
    }

    /// Records both sides of `record` (sent and received) into the batch when
    /// history tracking is on and the notification was emitted by the
    /// transaction in `container`.
    ///
    /// NEP-11 and NEP-17 store the same [`TokenTransfer`] payload and differ only
    /// in the key layout, so `build_key` builds it from the user, the block
    /// timestamp and the notification index; `transfer_index` advances once a
    /// transfer has been recorded.
    pub fn record_transaction_transfer<K: Serializable>(
        &mut self,
        container: Option<&Arc<dyn Verifiable>>,
        sent_prefix: u8,
        received_prefix: u8,
        record: &TransferRecord,
        transfer_index: &mut u32,
        build_key: impl Fn(UInt160, u64, u32) -> K,
    ) {
        self.record_transfer_inner(
            container,
            false,
            sent_prefix,
            received_prefix,
            record,
            transfer_index,
            build_key,
        );
    }

    /// Records both sides of `record`, falling back to the current block hash
    /// for system executions without a transaction (`Nep17Tracker.OnPersist`, Neo v3.11.6).
    pub fn record_block_or_transaction_transfer<K: Serializable>(
        &mut self,
        container: Option<&Arc<dyn Verifiable>>,
        sent_prefix: u8,
        received_prefix: u8,
        record: &TransferRecord,
        transfer_index: &mut u32,
        build_key: impl Fn(UInt160, u64, u32) -> K,
    ) {
        self.record_transfer_inner(
            container,
            true,
            sent_prefix,
            received_prefix,
            record,
            transfer_index,
            build_key,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_transfer_inner<K: Serializable>(
        &mut self,
        container: Option<&Arc<dyn Verifiable>>,
        fallback_to_block_hash: bool,
        sent_prefix: u8,
        received_prefix: u8,
        record: &TransferRecord,
        transfer_index: &mut u32,
        build_key: impl Fn(UInt160, u64, u32) -> K,
    ) {
        if !self.should_track_history || !self.has_current_block {
            return;
        }
        let tx_hash = match container.and_then(|c| c.as_any().downcast_ref::<Transaction>()) {
            Some(tx) => tx.hash(),
            None if fallback_to_block_hash => self.current_block_hash,
            None => return,
        };
        let (timestamp_ms, block_index) = (self.current_timestamp_ms, self.current_height);

        let index = *transfer_index;
        let track_retention = self.retention_blocks.is_some();
        if record.from != UInt160::zero() {
            let key = build_key(record.from, timestamp_ms, index);
            let value = TokenTransfer {
                amount: record.amount.clone(),
                user_script_hash: record.to,
                block_index,
                tx_hash,
            };
            if self.put(sent_prefix, &key, &value).is_ok()
                && track_retention
                && let Ok(raw_key) = Self::key(sent_prefix, &key)
            {
                self.recorded_history_keys.push(raw_key);
            }
        }

        if record.to != UInt160::zero() {
            let key = build_key(record.to, timestamp_ms, index);
            let value = TokenTransfer {
                amount: record.amount.clone(),
                user_script_hash: record.from,
                block_index,
                tx_hash,
            };
            if self.put(received_prefix, &key, &value).is_ok()
                && track_retention
                && let Ok(raw_key) = Self::key(received_prefix, &key)
            {
                self.recorded_history_keys.push(raw_key);
            }
        }
        *transfer_index += 1;
    }
}

#[cfg(test)]
mod tests;
