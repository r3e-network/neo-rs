//! Shared base for token trackers.
//!
//! Provides common functionality for NEP-11 and NEP-17 trackers including
//! database operations and transfer record extraction.

use super::nep_11::Nep11Tracker;
use super::nep_17::Nep17Tracker;
use super::token_balance::TokenBalance;
use super::token_transfer::TokenTransfer;
use super::token_transfer_key::TokenTransferKey;
use crate::tokens_tracker::TrackerCheckpoint;
use crate::tokens_tracker::coverage::{IndexUpdate, Indexes};
use neo_execution::application_engine::{ApplicationEngine, NativeContractsCache};
use neo_execution::contract_state::ContractState;
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::native::PolicyContract;
use neo_execution::native::contract_management::{ContractManagement, PREFIX_CONTRACT};
use neo_execution::native::ledger_contract::{LedgerContract, PREFIX_BLOCK, PREFIX_CURRENT_BLOCK};
use neo_primitives::CallFlags;
use neo_primitives::TriggerType;
use neo_primitives::UInt160;
use neo_primitives::UInt256;
use neo_primitives::Verifiable;
use neo_primitives::codec::{Serializable, SerializableExtensions as SerializableExt};
use neo_primitives::constants::{MAX_STORAGE_KEY_SIZE, MAX_STORAGE_VALUE_SIZE};
use neo_protocol::ProtocolSettings;
use neo_protocol::payloads::Block;
use neo_protocol::payloads::Transaction;
use neo_storage::persistence::{
    DeltaRecordingStore, PersistenceDataCache, SeekDirection, Store, StoreSnapshot,
    commit_snapshot, with_exclusive_snapshot,
};
use neo_storage::{StorageItem, StorageKey};

/// Internal height-index prefix (`[0xfb, height_be(4), tracker_tag(1)]`) written
/// only when `retention_blocks` is enabled so aged transfer history entries can
/// be pruned in O(expired) time without touching live account balances.
const TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX: u8 = 0xfb;
const TRANSFER_KEY_PREFIX_LEN: usize = 1 + UInt160::LENGTH;
const TRANSFER_KEY_TS_END: usize = TRANSFER_KEY_PREFIX_LEN + 8;
const TRANSFER_KEY_NOTIF_OFFSET: usize = TRANSFER_KEY_TS_END + UInt160::LENGTH;
const TRANSFER_KEY_MIN_LEN: usize = TRANSFER_KEY_NOTIF_OFFSET + 4;
use neo_system::NeoSystem;
use neo_vm::OpCode;
use neo_vm::ScriptBuilder;
use neo_vm::StackItem;
use neo_vm::VmState;
use num_bigint::BigInt;
use parking_lot::Mutex;
use std::cell::OnceCell;
use std::sync::{Arc, Weak};

#[cfg(test)]
thread_local! {
    // Exercise an expired VM budget without depending on scheduler timing.
    pub(crate) static TEST_RPC_TIMEOUT: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(crate::session::DEFAULT_RPC_VM_TIMEOUT) };
}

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

/// Lazily derive the block used by ApplicationEngine.Run once per tracker pass or token query.
/// Read the supplied DataCache so uncommitted ledger and policy changes are visible.
pub(crate) struct BalanceContext<'a> {
    pub(crate) snapshot: &'a PersistenceDataCache,
    projected: OnceCell<Option<Block>>,
}

impl<'a> BalanceContext<'a> {
    pub(crate) fn new(snapshot: &'a PersistenceDataCache) -> Self {
        Self {
            snapshot,
            projected: OnceCell::new(),
        }
    }

    fn project(&self, settings: &ProtocolSettings) -> Option<Block> {
        let tip = StorageKey::create(LedgerContract::ID, PREFIX_CURRENT_BLOCK);
        let hash = self
            .snapshot
            .with_value_bytes(&tip, LedgerContract::decode_current_block_state)?
            .ok()?
            .hash;
        let key = StorageKey::create_with_uint256(LedgerContract::ID, PREFIX_BLOCK, &hash);
        let previous = self
            .snapshot
            .with_value_bytes(
                &key,
                crate::rpc_server_blockchain::RpcServerBlockchain::decode_stored_header,
            )?
            .ok()?;
        let interval = PolicyContract::rpc_milliseconds_per_block_cache(self.snapshot, settings)?;
        Some(crate::session::dummy_persisting_block(
            &previous, hash, interval,
        ))
    }

    pub(crate) fn block(&self, settings: &ProtocolSettings) -> Option<&Block> {
        self.projected
            .get_or_init(|| self.project(settings))
            .as_ref()
    }

    pub(super) fn can_call_native(&self, tracker: &TrackerBase, asset: &UInt160) -> bool {
        self.block(&tracker.settings).is_some()
            && PolicyContract::new()
                .is_blocked_snapshot(self.snapshot, asset)
                .is_ok_and(|blocked| !blocked)
    }

    pub(super) fn call(
        &self,
        tracker: &TrackerBase,
        asset: UInt160,
        gas: i64,
        calls: &[ContractCall<'_>],
    ) -> Option<ApplicationEngine> {
        let block = self.block(&tracker.settings)?;
        tracker.call_contract(self.snapshot, Some(block), asset, gas, calls)
    }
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

    /// Open a batch, preserving existing reset hooks on custom trackers.
    fn try_reset_batch(&mut self) -> Result<(), String> {
        self.reset_batch();
        Ok(())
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
    /// Upgrade while the node is live. Its service and callbacks own the trackers.
    pub neo_system: Weak<NeoSystem>,
    // Detached trackers can still query the caller's snapshot after node shutdown.
    settings: Arc<ProtocolSettings>,
    /// Index of the block being indexed by the current batch.
    current_height: u32,
    /// Hash of the block being indexed by the current batch.
    current_block_hash: UInt256,
    /// Timestamp (ms) of the block being indexed by the current batch.
    current_timestamp_ms: u64,
    /// Whether `begin_block` has been called at least once.
    has_current_block: bool,
    // The runtime coordinates the one cursor shared by all enabled trackers.
    // Standalone trackers own their cursor by default.
    pub(in crate::tokens_tracker) publish_watermark: bool,
    pub(in crate::tokens_tracker) indexes: Option<Indexes>,
    first_height: Option<u32>,
    skipped_through: Option<u32>,
    /// Optional sliding window of recent blocks to retain transfer history.
    pub retention_blocks: Option<u32>,
    /// Optional per-account cap on retained transfer history per direction
    /// (`sent` and `received` capped independently; balances are never pruned).
    pub max_transfers_per_account: Option<u32>,
    /// Per-tracker tag (`0xe9` for NEP-17, `0xf9` for NEP-11) partitioning
    /// height-index keys when multiple trackers share a store.
    tracker_tag: u8,
    /// Transfer keys written during the current block (populated only when
    /// `retention_blocks.is_some()`).
    recorded_history_keys: Vec<Vec<u8>>,
    /// `(transfer_prefix, user_script_hash)` pairs written during the open batch
    /// that need per-account pruning at commit time.
    touched_transfer_accounts: std::collections::HashSet<(u8, [u8; UInt160::LENGTH])>,
    /// Inclusive pruning cutoff or the first row/marker failure in the batch.
    pending_commit: Result<Option<u32>, String>,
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
            neo_system: Arc::downgrade(&neo_system),
            settings: neo_system.settings_arc(),
            current_height: 0,
            current_block_hash: UInt256::zero(),
            current_timestamp_ms: 0,
            has_current_block: false,
            publish_watermark: true,
            indexes: None,
            first_height: None,
            skipped_through: None,
            retention_blocks: None,
            max_transfers_per_account: None,
            tracker_tag: 0,
            recorded_history_keys: Vec::new(),
            touched_transfer_accounts: std::collections::HashSet::new(),
            pending_commit: Ok(None),
        }
    }

    /// Enables sliding-window transfer history retention for this tracker.
    #[must_use]
    pub fn with_retention_blocks(mut self, retention_blocks: Option<u32>, tracker_tag: u8) -> Self {
        self.retention_blocks = retention_blocks.filter(|&w| w > 0);
        self.tracker_tag = tracker_tag;
        let nep17 = tracker_tag == Nep17Tracker::rpc_prefixes().1;
        let nep11 = tracker_tag == Nep11Tracker::rpc_prefixes().1;
        self.indexes =
            (nep17 || nep11).then(|| Indexes::new(nep17, nep11, self.should_track_history));
        self
    }

    /// Enables a per-account recent transfer history cap (per direction).
    #[must_use]
    pub fn with_max_transfers_per_account(mut self, limit: Option<u32>) -> Self {
        self.max_transfers_per_account = limit.filter(|&n| n > 0);
        self
    }

    /// Starts indexing `block` without cloning the block payload.
    pub fn begin_block(&mut self, block: &Block) {
        if self.first_height.is_some() {
            if block.index() < self.current_height && self.pending_commit.is_ok() {
                self.pending_commit = Err("token batch heights must be ordered".into());
            } else if block.index() > self.current_height.saturating_add(1) {
                self.skipped_through = Some(block.index() - 1);
            }
        } else {
            self.first_height = Some(block.index());
        }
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

    // Validate the entire marker before deleting anything. An invalid length,
    // foreign prefix or mismatched block must never turn into a storage delete.
    fn history_keys<'a>(
        snapshot: &dyn StoreSnapshot,
        tag: u8,
        height: u32,
        mut bytes: &'a [u8],
    ) -> Option<Vec<&'a [u8]>> {
        let (_, sent11, received11) = Nep11Tracker::rpc_prefixes();
        let (_, sent17, received17) = Nep17Tracker::rpc_prefixes();
        let received = if tag == sent11 {
            received11
        } else if tag == sent17 {
            received17
        } else {
            return None;
        };
        let mut keys = Vec::new();
        while !bytes.is_empty() {
            let (len, rest) = bytes.split_first_chunk::<4>()?;
            let (key, rest) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
            let (&prefix, payload) = key.split_first()?;
            if prefix != tag && prefix != received {
                return None;
            }
            let tail = payload.get(TokenTransferKey::default().size()..)?;
            if tag == sent11 {
                // NEP-11 token IDs have at most 64 bytes and a one-byte length.
                let (&size, token) = tail.split_first()?;
                if token.len() > MAX_STORAGE_KEY_SIZE || usize::from(size) != token.len() {
                    return None;
                }
            } else if !tail.is_empty() {
                return None;
            }

            // TokenTransfer stores block_index after user_script_hash. Missing
            // rows are already pruned. A reused key may now refer to a newer block.
            let mut matches = false;
            if snapshot.with_raw_value_bytes(key, &mut |value| {
                matches = value.get(UInt160::LENGTH..UInt160::LENGTH + 4)
                    == Some(height.to_le_bytes().as_slice());
            }) {
                if !matches {
                    return None;
                }
                keys.push(key);
            }
            bytes = rest;
        }
        Some(keys)
    }

    /// Prune in the same write view that contains the range's pending markers.
    pub(in crate::tokens_tracker) fn prune_history(
        snapshot: &mut dyn StoreSnapshot,
        cutoff: u32,
        enabled: impl Fn(u8) -> bool,
    ) -> Result<bool, String> {
        // The exclusive upper bound includes both standard tags at cutoff.
        let mut cursor = Self::history_index_key(cutoff, u8::MAX);
        let mut limit = 4;
        let mut changed = false;
        loop {
            // A page can contain only retired tags. Advance by scanned keys,
            // without decoding their values or skipping a later matching page.
            let (page, full) = snapshot.seek_filtered_backward_bytes(
                &[TRANSFER_HISTORY_HEIGHT_INDEX_PREFIX],
                &mut cursor,
                limit,
                &|marker| marker.len() == 6 && enabled(marker[5]),
            );
            for (marker, bytes) in page {
                let height = u32::from_be_bytes([marker[1], marker[2], marker[3], marker[4]]);
                let Some(keys) = Self::history_keys(snapshot, marker[5], height, &bytes) else {
                    continue;
                };
                for key in keys {
                    snapshot
                        .delete(key.to_vec())
                        .map_err(|err| format!("history prune delete failed: {err}"))?;
                }
                snapshot
                    .delete(marker)
                    .map_err(|err| format!("history index delete failed: {err}"))?;
                changed = true;
            }
            if !full {
                return Ok(changed);
            }
            limit = (limit * 2).min(64);
        }
    }

    /// Retains only the newest `limit` transfer history rows for `(prefix, user)`,
    /// matching Neo C# `QueryTransfersDescending` ordering:
    /// 1. strictly descending `timestamp_ms` (big-endian bytes `21..29`);
    /// 2. on the boundary timestamp, highest `block_xfer_notification_index`
    ///    (little-endian `u32` at bytes `49..53`), breaking equal indices by
    ///    earlier backward-seek position (higher raw key bytes).
    ///
    /// Never touches balance prefixes (`0xe8` / `0xf8`) and requires zero extra
    /// metadata keys.
    pub(in crate::tokens_tracker) fn prune_account_transfers(
        snapshot: &mut dyn StoreSnapshot,
        prefix: u8,
        user: &[u8; UInt160::LENGTH],
        limit: u32,
    ) -> Result<usize, String> {
        let (_, sent17, recv17) = Nep17Tracker::rpc_prefixes();
        let (_, sent11, recv11) = Nep11Tracker::rpc_prefixes();
        if limit == 0
            || (prefix != sent17 && prefix != recv17 && prefix != sent11 && prefix != recv11)
        {
            return Ok(0);
        }

        let mut account_prefix = [0u8; TRANSFER_KEY_PREFIX_LEN];
        account_prefix[0] = prefix;
        account_prefix[1..].copy_from_slice(user);

        let mut remaining = limit as usize;
        let mut current_ts: Option<u64> = None;
        let mut same_ts_keys: Vec<(u32, usize, Vec<u8>)> = Vec::new();
        let mut seek_order: usize = 0;
        let mut past_boundary = false;
        let mut to_delete: Vec<Vec<u8>> = Vec::new();

        let flush_same_ts = |same_ts: &mut Vec<(u32, usize, Vec<u8>)>,
                             remaining: &mut usize,
                             past_boundary: &mut bool,
                             to_delete: &mut Vec<Vec<u8>>| {
            if same_ts.is_empty() {
                return;
            }
            if same_ts.len() <= *remaining {
                *remaining -= same_ts.len();
                same_ts.clear();
                if *remaining == 0 {
                    *past_boundary = true;
                }
                return;
            }
            // Boundary timestamp: keep highest notification index first,
            // breaking ties by earlier backward-seek position.
            same_ts.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (_, _, key) in same_ts.drain(*remaining..) {
                to_delete.push(key);
            }
            same_ts.clear();
            *remaining = 0;
            *past_boundary = true;
        };

        let mut cursor: Option<Vec<u8>> = None;
        let mut page_size = (limit as usize).saturating_add(1).clamp(16, 64);
        loop {
            let page = snapshot.seek_limited_bytes(
                Some(&account_prefix),
                cursor.as_deref(),
                SeekDirection::Backward,
                page_size,
            );
            let full = page.len() == page_size;
            if full {
                cursor = page.last().map(|(k, _)| k.clone());
            }
            for (key, _) in page {
                if key.len() < TRANSFER_KEY_MIN_LEN {
                    continue;
                }
                if past_boundary {
                    to_delete.push(key);
                    continue;
                }
                let ts = u64::from_be_bytes(
                    key[TRANSFER_KEY_PREFIX_LEN..TRANSFER_KEY_TS_END]
                        .try_into()
                        .unwrap(),
                );
                let notif_idx = u32::from_le_bytes(
                    key[TRANSFER_KEY_NOTIF_OFFSET..TRANSFER_KEY_MIN_LEN]
                        .try_into()
                        .unwrap(),
                );
                if current_ts != Some(ts) {
                    flush_same_ts(
                        &mut same_ts_keys,
                        &mut remaining,
                        &mut past_boundary,
                        &mut to_delete,
                    );
                    if past_boundary {
                        to_delete.push(key);
                        continue;
                    }
                    current_ts = Some(ts);
                }
                same_ts_keys.push((notif_idx, seek_order, key));
                seek_order += 1;
            }
            if !full {
                break;
            }
            page_size = (page_size * 2).min(256);
        }

        flush_same_ts(
            &mut same_ts_keys,
            &mut remaining,
            &mut past_boundary,
            &mut to_delete,
        );

        let deleted = to_delete.len();
        for key in to_delete {
            snapshot
                .delete(key)
                .map_err(|err| format!("account transfer cap prune delete failed: {err}"))?;
        }
        Ok(deleted)
    }

    /// Stage this block's marker and advance the cutoff even on empty blocks.
    /// Pruning runs only once at commit, after all the batch's writes are visible.
    pub fn finalize_block_retention(&mut self) {
        let Some(window) = self.retention_blocks.filter(|&w| w > 0) else {
            return;
        };
        let recorded = std::mem::take(&mut self.recorded_history_keys);
        if !self.should_track_history || !self.has_current_block || self.pending_commit.is_err() {
            return;
        }
        let Some(snapshot) = self.snapshot.as_mut() else {
            return;
        };
        let cutoff = self.current_height.checked_sub(window);
        self.pending_commit = if recorded.is_empty() {
            Ok(cutoff)
        } else {
            let marker = Self::history_index_key(self.current_height, self.tracker_tag);
            with_exclusive_snapshot(snapshot, "tokens tracker retention", |snapshot| {
                snapshot
                    .put(marker, Self::encode_key_list(&recorded))
                    .map_err(|err| format!("history index put failed: {err}"))?;
                Ok(cutoff)
            })
        };
    }

    /// Index of the block being indexed, or `0` before the first one.
    pub fn current_height(&self) -> u32 {
        self.current_height
    }

    /// Returns whether an uncommitted batch snapshot is currently open.
    pub fn has_open_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }

    /// Identifies the block behind this tracker's pending snapshot.
    pub(crate) fn indexed_tip(&self) -> Option<(u32, UInt256)> {
        self.has_current_block
            .then_some((self.current_height, self.current_block_hash))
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
        self.discard_batch();
        self.snapshot = Some(self.db.snapshot());
    }

    pub(crate) fn try_reset_batch(&mut self) -> Result<(), String> {
        self.discard_batch();
        self.snapshot = Some(self.db.try_snapshot().map_err(|err| err.to_string())?);
        Ok(())
    }

    pub(crate) fn discard_batch(&mut self) {
        self.snapshot = None;
        self.first_height = None;
        self.skipped_through = None;
        self.pending_commit = Ok(None);
        self.recorded_history_keys.clear();
        self.touched_transfer_accounts.clear();
    }

    pub(crate) fn reset_after_rollback(&mut self) {
        self.discard_batch();
        self.current_height = 0;
        self.current_block_hash = UInt256::zero();
        self.current_timestamp_ms = 0;
        self.has_current_block = false;
    }

    /// Loads the persisted durable height watermark from `snapshot`, if present.
    pub(crate) fn load_persisted_height_from_snapshot(snapshot: &dyn StoreSnapshot) -> Option<u32> {
        TrackerCheckpoint::load_height(snapshot).ok().flatten()
    }

    /// Loads the persisted durable height watermark from `store`, if present.
    pub(in crate::tokens_tracker) fn load_persisted_height(store: &dyn Store) -> Option<u32> {
        let snapshot = store.try_snapshot().ok()?;
        Self::load_persisted_height_from_snapshot(snapshot.as_ref())
    }

    /// Commits the current snapshot to the database and clears it.
    pub fn commit(&mut self) -> Result<(), crate::rpc_error::RpcError> {
        let Some(mut snapshot) = self.snapshot.take() else {
            return Ok(());
        };
        let error =
            |message| crate::rpc_error::RpcError::internal_server_error().with_data(message);
        let cutoff = std::mem::replace(&mut self.pending_commit, Ok(None)).map_err(error)?;
        let touched = std::mem::take(&mut self.touched_transfer_accounts);
        // Isolated replay workers cannot see preceding ranges. The ordered
        // committer prunes their merged deltas using the range's end height
        // and per-account transfer cap.
        if !self.db.as_any().is::<DeltaRecordingStore>() {
            if let Some(cutoff) = cutoff {
                with_exclusive_snapshot(&mut snapshot, "tokens tracker retention", |snapshot| {
                    Self::prune_history(snapshot, cutoff, |tag| tag == self.tracker_tag)
                })
                .map_err(error)?;
            }
            if let Some(limit) = self.max_transfers_per_account.filter(|&n| n > 0)
                && !touched.is_empty()
            {
                with_exclusive_snapshot(
                    &mut snapshot,
                    "tokens tracker per-account cap",
                    |snapshot| {
                        for (prefix, user) in &touched {
                            Self::prune_account_transfers(snapshot, *prefix, user, limit)?;
                        }
                        Ok(())
                    },
                )
                .map_err(error)?;
            }
            if self.has_current_block && self.publish_watermark {
                with_exclusive_snapshot(&mut snapshot, "tokens tracker checkpoint", |snapshot| {
                    TrackerCheckpoint::write(
                        snapshot,
                        self.settings.network,
                        self.current_height,
                        Some(self.current_block_hash),
                        true,
                        self.indexes.map(|indexes| IndexUpdate::Blocks {
                            indexes,
                            first: self.first_height,
                            skipped_through: self.skipped_through,
                        }),
                    )
                })
                .map_err(error)?;
            } else if self.has_current_block
                && self.indexes.is_some_and(|indexes| indexes.started_empty)
            {
                with_exclusive_snapshot(&mut snapshot, "token index start", |snapshot| {
                    TrackerCheckpoint::preserve_empty_start(snapshot, self.settings.network)
                })
                .map_err(error)?;
            }
        }
        commit_snapshot(&mut snapshot, "snapshot commit").map_err(error)
    }

    fn key<K: Serializable>(prefix: u8, key: &K) -> Result<Vec<u8>, String> {
        // Serializers can observe the initial writer position. Keep it at zero
        // and reserve one additional byte so prepending the prefix won't grow it.
        let mut writer = neo_primitives::codec::BinaryWriter::with_capacity(key.size() + 1);
        key.serialize(&mut writer).map_err(|e| e.to_string())?;
        let mut bytes = writer.into_bytes();
        bytes.insert(0, prefix);
        Ok(bytes)
    }

    // Tracker callbacks keep visiting notifications after a failed write.
    // Return the immediate error and also prevent this snapshot from publishing
    // any rows or checkpoint, even if later writes and retention would succeed.
    fn row_error(&mut self, message: String) -> crate::rpc_error::RpcError {
        if self.pending_commit.is_ok() {
            self.pending_commit = Err(message.clone());
        }
        crate::rpc_error::RpcError::internal_server_error().with_data(message)
    }

    /// Stores a key-value pair with the given prefix and optionally returns the serialized key bytes.
    fn put_with_key<K: Serializable, V: Serializable>(
        &mut self,
        prefix: u8,
        key: &K,
        value: &V,
        keep_key: bool,
    ) -> Result<Option<Vec<u8>>, crate::rpc_error::RpcError> {
        let Some(snapshot_arc) = self.snapshot.as_mut() else {
            return Ok(None);
        };
        with_exclusive_snapshot(snapshot_arc, "storage put", |snapshot| {
            let key_bytes = Self::key(prefix, key)?;
            let retained = keep_key.then(|| key_bytes.clone());
            let value_bytes = value.to_array().map_err(|e| e.to_string())?;
            snapshot
                .put(key_bytes, value_bytes)
                .map_err(|e| format!("storage put failed: {e}"))?;
            Ok(retained)
        })
        .map_err(|e| self.row_error(e))
    }

    /// Stores a key-value pair with the given prefix.
    pub fn put<K: Serializable, V: Serializable>(
        &mut self,
        prefix: u8,
        key: &K,
        value: &V,
    ) -> Result<(), crate::rpc_error::RpcError> {
        self.put_with_key(prefix, key, value, false).map(|_| ())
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
        .map_err(|e| self.row_error(e))
    }

    /// Record a failed balance lookup in the same batch as the last good row.
    /// A successful lookup normally has no marker to delete. Isolated replay
    /// workers must still emit the tombstone for failures in preceding ranges.
    pub(super) fn update_balance_marker(&mut self, key: &[u8], unresolved: bool) {
        let Some(snapshot) = self.snapshot.as_mut() else {
            return;
        };
        if !unresolved
            && !self.db.as_any().is::<DeltaRecordingStore>()
            && !snapshot.has_record_bytes(key)
        {
            return;
        }
        let height = self.current_height;
        let result = with_exclusive_snapshot(snapshot, "token balance marker", |view| {
            if unresolved {
                view.put(key.to_vec(), height.to_be_bytes().to_vec())
            } else {
                view.delete(key.to_vec())
            }
            .map_err(|err| format!("token balance marker update failed: {err}"))
        });
        if let Err(error) = result {
            self.row_error(error);
        }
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
        Self::run_script(snapshot, block, &self.settings, gas_limit, &script, None).ok()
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
        Self::run_script_allow_fault_with_timeout(
            snapshot,
            block,
            settings,
            gas,
            script,
            script_hash,
            Self::rpc_vm_timeout(),
        )
    }

    pub(crate) fn run_script_allow_fault_with_timeout(
        snapshot: &PersistenceDataCache,
        block: Option<&Block>,
        settings: &ProtocolSettings,
        gas: i64,
        script: &[u8],
        script_hash: Option<UInt160>,
        timeout: std::time::Duration,
    ) -> Result<ApplicationEngine, crate::rpc_error::RpcError> {
        Self::run_script_inner_with_timeout(
            snapshot,
            block,
            settings,
            gas,
            script,
            script_hash,
            true,
            timeout,
        )
        .map_err(|e| crate::rpc_error::RpcError::internal_server_error().with_data(e))
    }

    /// Reuse a deployment decoded for this metadata query, without modifying
    /// the live engine or the process-wide contract cache.
    pub(crate) fn run_native_metadata(
        snapshot: &PersistenceDataCache,
        block: &Block,
        settings: &ProtocolSettings,
        gas: i64,
        script: Vec<u8>,
        native: Arc<ContractState>,
    ) -> Result<ApplicationEngine, String> {
        Self::run_native_metadata_with_timeout(
            snapshot,
            block,
            settings,
            gas,
            script,
            native,
            Self::rpc_vm_timeout(),
        )
    }

    pub(crate) fn run_native_metadata_with_timeout(
        snapshot: &PersistenceDataCache,
        block: &Block,
        settings: &ProtocolSettings,
        gas: i64,
        script: Vec<u8>,
        native: Arc<ContractState>,
        timeout: std::time::Duration,
    ) -> Result<ApplicationEngine, String> {
        let Some(cache) = NativeContractsCache::try_for_rpc_native_contract(native) else {
            return Self::run_script_inner_with_timeout(
                snapshot,
                Some(block),
                settings,
                gas,
                &script,
                None,
                true,
                timeout,
            );
        };
        let mut engine = ApplicationEngine::new_with_shared_block_and_cache(
            TriggerType::Application,
            None,
            Arc::new(snapshot.clone()),
            Some(Arc::new(block.clone())),
            settings.clone(),
            gas,
            Arc::new(Mutex::new(cache)),
            None,
            neo_execution::native::composition::default_native_services(),
        )
        .map_err(|error| error.to_string())?;
        Self::execute_script_with_timeout(&mut engine, script, None, true, timeout)?;
        Ok(engine)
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
        Self::run_script_inner_with_timeout(
            snapshot,
            block,
            settings,
            gas,
            script,
            script_hash,
            allow_fault,
            Self::rpc_vm_timeout(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_script_inner_with_timeout(
        snapshot: &PersistenceDataCache,
        block: Option<&Block>,
        settings: &ProtocolSettings,
        gas: i64,
        script: &[u8],
        script_hash: Option<UInt160>,
        allow_fault: bool,
        timeout: std::time::Duration,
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
        Self::execute_script_with_timeout(
            &mut engine,
            script.to_vec(),
            script_hash,
            allow_fault,
            timeout,
        )?;
        Ok(engine)
    }

    pub(crate) fn rpc_vm_timeout() -> std::time::Duration {
        #[cfg(test)]
        {
            TEST_RPC_TIMEOUT.get()
        }
        #[cfg(not(test))]
        {
            crate::session::DEFAULT_RPC_VM_TIMEOUT
        }
    }

    fn execute_script_with_timeout(
        engine: &mut ApplicationEngine,
        script: Vec<u8>,
        script_hash: Option<UInt160>,
        allow_fault: bool,
        timeout: std::time::Duration,
    ) -> Result<(), String> {
        engine
            .load_script(script, CallFlags::ALL, script_hash)
            .map_err(|error| error.to_string())?;
        engine.set_execution_deadline(Some(std::time::Instant::now() + timeout));
        if allow_fault {
            let _ = engine.execute_allow_fault();
        } else {
            engine.execute().map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Extracts a transfer record from a `Transfer` notification payload.
    pub fn get_transfer_record(
        asset: &UInt160,
        state_items: &[StackItem],
    ) -> Option<TransferRecord> {
        fn address(item: &StackItem) -> Option<UInt160> {
            match item {
                StackItem::Null => Some(UInt160::zero()),
                StackItem::ByteString(bytes) if bytes.len() == UInt160::LENGTH => {
                    UInt160::from_bytes(bytes).ok()
                }
                _ => None,
            }
        }

        let [from, to, amount, tail @ ..] = state_items else {
            return None;
        };
        if (from.is_null() && to.is_null())
            || !matches!(amount, StackItem::ByteString(_) | StackItem::Integer(_))
        {
            return None;
        }
        let token = match tail {
            [] => None,
            [StackItem::ByteString(bytes)] if bytes.len() <= MAX_STORAGE_KEY_SIZE => Some(bytes),
            _ => return None,
        };

        Some(TransferRecord {
            asset: *asset,
            from: address(from)?,
            to: address(to)?,
            amount: amount.as_integer().ok()?,
            token_id: token.map(|bytes| bytes.to_vec()),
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
        // Re-read each deployment because a visitor may change the snapshot.
        // Only reuse successful decodes of the same asset and complete bytes.
        let mut recent: [Option<(UInt160, StorageItem, bool)>; 2] = [None, None];
        let mut supports_standard = |asset: &UInt160| {
            let key =
                StorageKey::create_with_uint160(ContractManagement::ID, PREFIX_CONTRACT, asset);
            let Some(item) = snapshot.get(&key) else {
                return false;
            };
            let bytes = item.value();
            if bytes.is_empty() {
                return false;
            }
            for (hash, previous, supported) in recent.iter().flatten() {
                if hash == asset && previous.value() == bytes {
                    return *supported;
                }
            }
            let Ok(contract) = ContractManagement::deserialize_contract_state(bytes) else {
                return false;
            };
            let supported = contract.manifest.supports_standard(standard);
            if bytes.len() <= MAX_STORAGE_VALUE_SIZE {
                recent[1] = recent[0].take();
                recent[0] = Some((*asset, item, supported));
            }
            supported
        };

        let mut transfer_index: u32 = 0;
        for app in executed_list {
            if app.vm_state.contains(VmState::FAULT) {
                continue;
            }
            for notify in &app.notifications {
                if notify.event_name != "Transfer" || notify.state.len() != expected_state_items {
                    continue;
                }

                if !supports_standard(&notify.script_hash) {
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
        let track_account_cap = self.max_transfers_per_account.is_some();
        if record.from != UInt160::zero() {
            let key = build_key(record.from, timestamp_ms, index);
            let value = TokenTransfer {
                amount: record.amount.clone(),
                user_script_hash: record.to,
                block_index,
                tx_hash,
            };
            if let Ok(raw_key) = self.put_with_key(sent_prefix, &key, &value, track_retention) {
                if let Some(raw_key) = raw_key {
                    self.recorded_history_keys.push(raw_key);
                }
                if track_account_cap {
                    self.touched_transfer_accounts
                        .insert((sent_prefix, record.from.as_bytes()));
                }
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
            if let Ok(raw_key) = self.put_with_key(received_prefix, &key, &value, track_retention) {
                if let Some(raw_key) = raw_key {
                    self.recorded_history_keys.push(raw_key);
                }
                if track_account_cap {
                    self.touched_transfer_accounts
                        .insert((received_prefix, record.to.as_bytes()));
                }
            }
        }
        *transfer_index += 1;
    }
}

#[cfg(test)]
mod tests;
