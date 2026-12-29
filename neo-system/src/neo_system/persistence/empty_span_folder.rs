//! Closed-form `O(1)` algebraic empty-block span folder & coalesced mixed-batch
//! importer (`NCSP`).
//!
//! For any contiguous empty-block span `[start_height, end_height]` (`start_height >= 1`)
//! that contains no hardfork activation height, no `NeoToken::PREFIX_GAS_PER_BLOCK`
//! mutation, and no expiring `TemporaryStorage` entry:
//!
//! - `GasToken::on_persist`, `Notary::on_persist`, and `OracleContract::post_persist`
//!   are exact no-ops.
//! - `ContractManagement::on_persist` is an exact no-op.
//! - `TemporaryStorage::post_persist` is an exact no-op.
//! - `NeoToken::on_persist` refreshes `PREFIX_COMMITTEE` at the first height `h_first`
//!   where `h_first % M == 0` (leaving `[start_height .. h_first - 1]` on the old
//!   committee and `[h_first ..= end_height]` on the refreshed committee).
//! - `NeoToken::post_persist` accumulates `committee_reward = gas_per_block * 10%`
//!   across `M` committee accounts via modular arithmetic (`O(M)` additions) and
//!   adds `refresh_count * per_refresh_voter_reward` to each committee member's
//!   `PREFIX_VOTER_REWARD_PER_COMMITTEE` slot (`O(M)` multiply-adds).
//! - `LedgerContract::PREFIX_CURRENT_BLOCK` advances directly to `(end_block_hash, end_height)`.
//! - Because Neo's MPT excludes `LedgerContract (-4)` and `STATE_ROOT_STORAGE_ID`,
//!   updating the MPT once with the net `<= 44` contract keys produces the **100%
//!   bit-for-bit identical `StateRoot(end_height)`** as executing every block individually.

use super::block_flow::{AsyncStateRootBatchGuard, FlatHistoryBatchGuard, PhysicalBatchGuard};
use super::fast_path_kernel::HardforkTables;
use super::simple_tx_fast_path::SimpleTxFastState;
use super::snapshot_store::SystemSnapshotStore;
use super::*;
use neo_execution::{GasToken, LedgerContract, NeoToken, PolicyContract, TemporaryStorage};
use neo_primitives::codec::BinaryWriter;
use neo_primitives::{UInt160, UInt256};
use neo_protocol::Hardfork;
use neo_protocol::payloads::Header;
use neo_storage::persistence::ReadOnlyStoreGeneric;
use neo_storage::persistence::data_cache::RawWriteArena;
use neo_storage::{StorageItem, StorageKey};
use std::collections::BTreeMap;

const ALLOWED_FAST_NATIVE_MASK: u32 =
    PersistenceDataCache::native_contract_mask_bit(LedgerContract::ID)
        | PersistenceDataCache::native_contract_mask_bit(GasToken::ID);
const POLICY_AND_NEO_MASK: u32 = PersistenceDataCache::native_contract_mask_bit(PolicyContract::ID)
    | PersistenceDataCache::native_contract_mask_bit(NeoToken::ID);

/// Logical item executed inside a coalesced `NCSP` physical write-back batch.
#[derive(Debug, Clone)]
pub enum NcspBatchItem {
    /// Contiguous empty-block span folded algebraically in `O(M)`.
    EmptySpan {
        /// First height in the empty span (`>= 1`).
        start_height: u32,
        /// Number of empty blocks (`>= 1`).
        count: u32,
        /// Block hash of `start_height + count - 1`.
        end_block_hash: UInt256,
        /// Optional reconstructed headers and hashes for traceable empty blocks.
        traceable_headers: Option<Vec<(Header, UInt256)>>,
    },
    /// Transaction-bearing or boundary block executed via fast path or canonical VM.
    Block(Arc<Block>),
}

impl NcspBatchItem {
    fn height_bounds(&self) -> Result<(u32, u32, Option<UInt256>), String> {
        match self {
            Self::EmptySpan {
                start_height,
                count,
                end_block_hash,
                traceable_headers,
            } => {
                if *count == 0 {
                    return Err("empty span count must be >= 1".to_string());
                }
                if *start_height == 0 {
                    return Err(
                        "cannot fold genesis block (height 0) into an empty span".to_string()
                    );
                }
                let end_height = start_height
                    .checked_add(*count - 1)
                    .ok_or_else(|| "empty span end height overflows u32".to_string())?;
                if let Some(hdrs) = traceable_headers {
                    if hdrs.len() != *count as usize {
                        return Err(format!(
                            "traceable header count {} does not match empty span count {count}",
                            hdrs.len()
                        ));
                    }
                    if let Some((_, last_hash)) = hdrs.last()
                        && last_hash != end_block_hash
                    {
                        return Err(format!(
                            "traceable header tail hash {last_hash} does not match span end hash {end_block_hash}"
                        ));
                    }
                }
                Ok((*start_height, end_height, Some(*end_block_hash)))
            }
            Self::Block(block) => {
                let h = block.index();
                Ok((h, h, Some(block.hash())))
            }
        }
    }
}

struct EmptySpanBatchContext {
    tables: HardforkTables,
    activations: Vec<u32>,
    has_future_gas_records: bool,
    committee_count: usize,
    committee_count_u32: u32,
}

impl EmptySpanBatchContext {
    fn load(
        settings: &neo_protocol::ProtocolSettings,
        snapshot: &PersistenceDataCache,
        from_height: u32,
    ) -> Result<Self, String> {
        let committee_count = settings.committee_members_count();
        if committee_count == 0 {
            return Err("cannot apply closed-form empty span with empty committee".to_string());
        }
        let committee_count_u32 = u32::try_from(committee_count)
            .map_err(|_| "committee member count exceeds u32".to_string())?;
        let tables = HardforkTables::load(settings, snapshot);
        let activations = tables.collect_activation_heights();
        let has_future_gas_records =
            NeoToken::new().has_gas_per_block_record_after(snapshot, from_height.saturating_add(1));
        Ok(Self {
            tables,
            activations,
            has_future_gas_records,
            committee_count,
            committee_count_u32,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_empty_span_to_snapshot(
    ctx: &EmptySpanBatchContext,
    settings: &neo_protocol::ProtocolSettings,
    target_snapshot: &PersistenceDataCache,
    raw_arena_snapshot: &PersistenceDataCache,
    trace_bw: &mut BinaryWriter,
    start_height: u32,
    count: u32,
    end_block_hash: UInt256,
    traceable_headers: Option<&[(Header, UInt256)]>,
) -> Result<bool, String> {
    let end_height = start_height + count - 1;
    if let Some(&hf_height) = ctx
        .activations
        .iter()
        .find(|&&h| h >= start_height && h <= end_height)
    {
        return Err(format!(
            "empty span {start_height}..={end_height} crosses hardfork activation at {hf_height}"
        ));
    }

    let neo = NeoToken::new();
    // `NeoToken::post_persist` at height `h` reads `PREFIX_GAS_PER_BLOCK` up to `h + 1`.
    // Any mutation at `start_height + 1` is already active for the whole span; only a
    // record in `(start_height + 1)..=(end_height + 1)` changes the rate mid-span.
    if start_height < end_height && ctx.has_future_gas_records {
        let range_end_probe = end_height.saturating_add(1);
        let mut h = start_height.saturating_add(2);
        while h <= range_end_probe {
            if neo.has_gas_per_block_record_at(target_snapshot, h) {
                return Err(format!(
                    "empty span {start_height}..={end_height} crosses gas_per_block change at {h}"
                ));
            }
            if h == u32::MAX {
                break;
            }
            h += 1;
        }
    }

    if ctx.tables.is_active(Hardfork::HfHuyao, end_height)
        && let Some(min_ts) = TemporaryStorage::earliest_valid_till_ms(target_snapshot)
        && traceable_headers.is_none_or(|hdrs| hdrs.iter().any(|(h, _)| h.timestamp() > min_ts))
    {
        return Err(format!(
            "empty span {start_height}..={end_height} crosses TemporaryStorage expiration ({min_ts})"
        ));
    }

    if let Some(hdrs) = traceable_headers
        && hdrs
            .iter()
            .any(|(h, _)| h.version() == 1 && !h.witness.verification_script().is_empty())
    {
        return Err(format!(
            "empty span {start_height}..={end_height} contains v1 header with verification script"
        ));
    }

    let gas_per_block =
        neo.get_gas_per_block_snapshot(target_snapshot, start_height.saturating_add(1));
    let committee_reward = NeoToken::committee_reward_i128(&gas_per_block)
        .ok_or_else(|| "committee reward overflows i128".to_string())?;
    if committee_reward < 0 {
        return Err("negative committee reward in empty span".to_string());
    }

    let committee_count = ctx.committee_count;
    let committee_count_u32 = ctx.committee_count_u32;
    let rem = start_height % committee_count_u32;
    let h_first = if rem == 0 {
        start_height
    } else {
        start_height.saturating_add(committee_count_u32 - rem)
    };

    let mut balance_deltas: BTreeMap<UInt160, i128> = BTreeMap::new();
    let mut total_supply_delta = 0i128;
    let mut committee_mutated = false;
    let mut contract_writes: Vec<(StorageKey, StorageItem)> =
        Vec::with_capacity(committee_count * 2 + 4);

    // Sub-span 1: `[start_height ..= min(end_height, h_first - 1)]` (0 refreshes).
    if start_height < h_first {
        let sub1_end = end_height.min(h_first - 1);
        let old_hashes = neo
            .committee_script_hashes_snapshot(target_snapshot, settings)
            .map_err(|e| e.to_string())?;
        if old_hashes.len() != committee_count {
            return Err(format!(
                "unexpected old committee size {} (expected {committee_count})",
                old_hashes.len()
            ));
        }
        if committee_reward > 0 {
            let sub1_len = u64::from(sub1_end - start_height) + 1;
            let delta_supply = i128::from(sub1_len)
                .checked_mul(committee_reward)
                .ok_or_else(|| "empty span total supply delta overflow".to_string())?;
            total_supply_delta = total_supply_delta
                .checked_add(delta_supply)
                .ok_or_else(|| "empty span total supply overflow".to_string())?;
            for h in start_height..=sub1_end {
                let idx = (h % committee_count_u32) as usize;
                let entry = balance_deltas.entry(old_hashes[idx]).or_insert(0);
                *entry = entry
                    .checked_add(committee_reward)
                    .ok_or_else(|| "empty span account delta overflow".to_string())?;
            }
        }
    }

    // Sub-span 2: `[h_first ..= end_height]` (`h_first % M == 0`, >= 1 refresh).
    if h_first <= end_height {
        let gorgon_enabled = ctx.tables.is_active(Hardfork::HfGorgon, h_first);
        let plan = neo
            .committee_refresh_plan_snapshot(
                target_snapshot,
                settings,
                &gas_per_block,
                gorgon_enabled,
            )
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!("failed to build closed-form committee refresh plan at height {h_first}")
            })?;
        if plan.script_hashes.len() != committee_count {
            return Err(format!(
                "unexpected refreshed committee size {} (expected {committee_count})",
                plan.script_hashes.len()
            ));
        }
        if !plan.committee_unchanged || !plan.skip_committee_write {
            committee_mutated = true;
        }
        if !plan.skip_committee_write {
            contract_writes.push((
                plan.committee_key,
                StorageItem::from_bytes(plan.encoded_committee),
            ));
        }
        let sub2_len = u64::from(end_height - h_first) + 1;
        let refresh_count = u64::from((end_height - h_first) / committee_count_u32) + 1;
        let refresh_count_i128 = i128::from(refresh_count);

        for (voter_key, per_refresh_delta) in plan.voter_reward_deltas {
            let current = NeoToken::read_non_negative_i128(target_snapshot, &voter_key)
                .ok_or_else(|| "voter reward exceeds i128".to_string())?;
            let total_delta = per_refresh_delta
                .checked_mul(refresh_count_i128)
                .ok_or_else(|| "voter reward delta overflow".to_string())?;
            let updated = current
                .checked_add(total_delta)
                .ok_or_else(|| "voter reward sum overflow".to_string())?;
            let (buf, len) = GasToken::encode_i128_signed_le(updated);
            contract_writes.push((voter_key, StorageItem::from_bytes(buf[..len].to_vec())));
        }

        if committee_reward > 0 {
            let m_u64 = u64::from(committee_count_u32);
            let full_cycles = sub2_len / m_u64;
            let tail = (sub2_len % m_u64) as usize;
            let delta_supply = i128::from(sub2_len)
                .checked_mul(committee_reward)
                .ok_or_else(|| "empty span sub2 supply overflow".to_string())?;
            total_supply_delta = total_supply_delta
                .checked_add(delta_supply)
                .ok_or_else(|| "empty span total supply overflow".to_string())?;
            for (j, account) in plan.script_hashes.iter().enumerate() {
                let hits = full_cycles + u64::from(j < tail);
                if hits == 0 {
                    continue;
                }
                let delta = i128::from(hits)
                    .checked_mul(committee_reward)
                    .ok_or_else(|| "committee hit delta overflow".to_string())?;
                let entry = balance_deltas.entry(*account).or_insert(0);
                *entry = entry
                    .checked_add(delta)
                    .ok_or_else(|| "committee account delta overflow".to_string())?;
            }
        }
    }

    let gas = GasToken::new();
    if total_supply_delta > 0 {
        let cur_supply = gas
            .total_supply_i128_snapshot(target_snapshot)
            .ok_or_else(|| "GasToken total supply exceeds i128".to_string())?;
        let new_supply = cur_supply
            .checked_add(total_supply_delta)
            .ok_or_else(|| "GasToken total supply overflow".to_string())?;
        contract_writes.push(GasToken::encode_total_supply_entry_i128(new_supply));
    }
    for (account, delta) in balance_deltas {
        if delta == 0 {
            continue;
        }
        let cur_balance = gas
            .balance_of_i128_snapshot(target_snapshot, &account)
            .ok_or_else(|| "GasToken account balance exceeds i128".to_string())?;
        let new_balance = cur_balance
            .checked_add(delta)
            .ok_or_else(|| "GasToken account balance overflow".to_string())?;
        contract_writes.push(GasToken::encode_account_entry_i128(&account, new_balance));
    }

    let ledger = LedgerContract::new();
    contract_writes.push(
        ledger
            .encode_current_block_entry(&end_block_hash, end_height)
            .map_err(|e| e.to_string())?,
    );

    target_snapshot
        .try_update_batch_uncached(contract_writes)
        .map_err(|e| e.to_string())?;

    if let Some(hdrs) = traceable_headers {
        let mut hash_arena = RawWriteArena::new();
        let mut body_arena = RawWriteArena::new();
        hash_arena.reserve(hdrs.len(), hdrs.len().saturating_mul(41));
        body_arena.reserve(hdrs.len(), hdrs.len().saturating_mul(200));
        for (header, block_hash) in hdrs {
            let (raw_hash_key, raw_block_key) = ledger
                .encode_empty_block_raw_into(header, block_hash, trace_bw)
                .map_err(|e| e.to_string())?;
            hash_arena.push(&raw_hash_key, block_hash.as_ref());
            body_arena.push(&raw_block_key, trace_bw.as_bytes());
        }
        raw_arena_snapshot
            .stage_commit_only_raw_arena(hash_arena)
            .map_err(|e| e.to_string())?;
        raw_arena_snapshot
            .stage_commit_only_raw_arena(body_arena)
            .map_err(|e| e.to_string())?;
    }

    NeoToken::advance_gas_per_block_memo(
        target_snapshot.store_token(),
        end_block_hash,
        end_height.saturating_add(1),
    );
    Ok(committee_mutated)
}

impl NeoSystem {
    /// Returns `true` if any active committing participant (other than
    /// `StateServiceCommitHandlers`) requires per-block execution receipts.
    ///
    /// Ancient zero-empty-block folding omits per-empty-block `Transfer` receipts,
    /// so `.ncsp` import fails closed when receipt-subscribing plugins such as
    /// `ApplicationLogs` or `TokensTracker` are attached.
    #[must_use]
    pub fn has_receipt_subscribing_participants(&self) -> bool {
        let context = self.context();
        if context.event_bus().has_application_executed_subscribers() {
            return true;
        }
        let fast_sync = context.is_fast_sync_mode();
        let state_ptr = self
            .state_commit_handlers()
            .map(|h| Arc::as_ptr(&h).cast::<()>());
        let committing = context.committing_handlers.read();
        committing.iter().any(|handler| {
            let is_state = state_ptr.is_some_and(|ptr| Arc::as_ptr(handler).cast::<()>() == ptr);
            !is_state
                && (!fast_sync || handler.run_during_fast_sync())
                && handler.needs_execution_receipts()
        })
    }

    /// Writes `PREFIX_TRACEABLE_LEDGER_FLOOR` (`(STATE_ROOT_STORAGE_ID, 0xf7)`) and
    /// optionally seeds `(PREFIX_BLOCK_HASH, floor - 1) -> window_prev_hash` so node
    /// startup hydration validates cleanly over the traceable tail window.
    pub fn set_traceable_ledger_floor(
        &self,
        floor_height: u32,
        prev_hash: UInt256,
    ) -> Result<(), String> {
        if floor_height <= 1 {
            return Ok(());
        }
        let tx = StoreTransaction::from_snapshot_with_config(
            self.store().snapshot(),
            DataCacheConfig::default(),
        );
        let cache = tx.cache().data_cache();
        let floor_key = StorageKey::create(
            neo_execution::stateless::STATE_ROOT_STORAGE_ID,
            neo_execution::ledger::PREFIX_TRACEABLE_LEDGER_FLOOR,
        );
        let floor_item = StorageItem::from_bytes(floor_height.to_be_bytes().to_vec());
        if cache.try_get_uncached(&floor_key).is_some() {
            cache
                .try_update(floor_key, floor_item)
                .map_err(|e| e.to_string())?;
        } else {
            cache
                .try_add(floor_key, floor_item)
                .map_err(|e| e.to_string())?;
        }
        let ledger = LedgerContract::new();
        let (ph_key, ph_item) = ledger.encode_block_hash_entry(floor_height - 1, &prev_hash);
        if cache.try_get_uncached(&ph_key).is_some() {
            cache
                .try_update(ph_key, ph_item)
                .map_err(|e| e.to_string())?;
        } else {
            cache.try_add(ph_key, ph_item).map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    }

    /// Stages sparse unsigned headers for ancient empty blocks referenced by
    /// historical contract calls into `LedgerContract` (`PREFIX_BLOCK_HASH` +
    /// witness-stripped `PREFIX_BLOCK`).
    pub fn stage_referenced_empty_headers(
        &self,
        headers: &[neo_protocol::UnsignedHeader],
    ) -> Result<(), String> {
        if headers.is_empty() {
            return Ok(());
        }
        let ledger = LedgerContract::new();
        let tx = StoreTransaction::from_snapshot_with_config(
            self.store().snapshot(),
            DataCacheConfig::default(),
        );
        let cache = tx.cache().data_cache();
        let mut writes = Vec::with_capacity(headers.len() * 2);
        for unsigned in headers {
            let block_hash = unsigned.hash();
            let header = Header::from_unsigned(
                unsigned.clone(),
                neo_protocol::witness::Witness::new(),
                Some(block_hash),
            );
            let ((hk, hi), (bk, bi)) = ledger
                .encode_empty_block_entries(&header, &block_hash)
                .map_err(|e| e.to_string())?;
            writes.push((hk, hi));
            writes.push((bk, bi));
        }
        cache
            .try_update_batch_uncached(writes)
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// Folds a contiguous span of `count` empty blocks `[start_height ..= start_height + count - 1]`
    /// in closed-form `O(M)` time inside a single atomic MDBX batch transaction, advancing
    /// `GasToken`, `NeoToken`, `LedgerContract::PREFIX_CURRENT_BLOCK`, and `StateService` MPT
    /// (`StateRoot(end_height)`).
    pub fn apply_closed_form_empty_span(
        &self,
        start_height: u32,
        count: u32,
        end_block_hash: UInt256,
        traceable_headers: Option<&[(Header, UInt256)]>,
    ) -> Result<(), String> {
        if count == 0 {
            return Ok(());
        }
        self.persist_ncsp_mixed_batch(
            vec![NcspBatchItem::EmptySpan {
                start_height,
                count,
                end_block_hash,
                traceable_headers: traceable_headers.map(<[_]>::to_vec),
            }],
            false,
        )
        .map(|_| ())
    }

    /// Executes a contiguous mixed sequence of [`NcspBatchItem::EmptySpan`] and
    /// [`NcspBatchItem::Block`] items inside **one** atomic MDBX `BlockWriteBack`
    /// transaction.
    ///
    /// When `fold_batch_mpt` is `true` (and `StateService` is running in pruned mode
    /// with no receipt subscribers), skips per-item MPT work and stages a single
    /// folded `StateRoot(batch_last_height)` at the end of the batch.
    pub fn persist_ncsp_mixed_batch(
        &self,
        items: Vec<NcspBatchItem>,
        fold_batch_mpt: bool,
    ) -> Result<usize, String> {
        if items.is_empty() {
            return Ok(0);
        }
        let mut batch_first_height = 0u32;
        let mut batch_last_height = 0u32;
        let mut batch_last_hash = UInt256::zero();
        let mut prev_end: Option<u32> = None;
        for (idx, item) in items.iter().enumerate() {
            let (s, e, h_opt) = item.height_bounds()?;
            if idx == 0 {
                batch_first_height = s;
            }
            if let Some(pe) = prev_end
                && s != pe.saturating_add(1)
            {
                return Err(format!(
                    "NCSP mixed batch is not contiguous: expected height {}, got {s}",
                    pe.saturating_add(1)
                ));
            }
            prev_end = Some(e);
            batch_last_height = e;
            if let Some(h) = h_opt {
                batch_last_hash = h;
            }
        }

        self.ensure_persistence_live()?;
        if GasToken::has_watched_account() {
            return Err(
                "cannot apply NCSP mixed batch while GasToken watched account is active"
                    .to_string(),
            );
        }

        let _ = self.empty_fast_cache.lock().take();
        let _ = self.simple_tx_fast_cache.lock().take();

        let context = self.context();
        let settings = self.settings();
        let batch_recorder = Arc::new(ExecutionRecorder::with_event_bus(
            context.event_bus().clone(),
        ));
        let batch_participants = self.commit_participants(Arc::clone(&batch_recorder))?;
        let native_engine_pool = Arc::clone(&self.native_engine_pool);
        let profiling_enabled = self
            .execution_stats
            .profiling_enabled
            .load(Ordering::Relaxed);
        let commit_profiler = profiling_enabled
            .then(|| Arc::clone(&self.execution_stats) as Arc<dyn StoreCommitProfiler>);
        let fast_sync = context.is_fast_sync_mode();
        let execution_mode = self.execution_mode();
        let needs_executed = batch_recorder.has_event_subscribers()
            || batch_participants.iter().any(|participant| {
                (!fast_sync || participant.run_during_fast_sync())
                    && participant.needs_execution_receipts()
            });
        let sole_state_handlers = self.sole_state_service_handlers(&context);
        let sole_state_store = sole_state_handlers
            .as_ref()
            .and_then(|_| context.state_store_typed().ok().flatten());
        let state_handlers = self.state_commit_handlers();
        let state_store = context.state_store().ok().flatten();
        if state_handlers
            .as_ref()
            .is_some_and(|h| h.needs_sync_root_on_commit(Some(context.as_ref())))
        {
            for item in &items {
                if let NcspBatchItem::EmptySpan {
                    start_height,
                    count,
                    ..
                } = item
                {
                    return Err(format!(
                        "cannot fold empty span {start_height}..={} while synchronous state-root callbacks are active",
                        start_height + count.saturating_sub(1)
                    ));
                }
            }
            let mut total = 0usize;
            for item in items {
                let NcspBatchItem::Block(block) = item else {
                    unreachable!("empty spans rejected above");
                };
                self.persist_block_internal(
                    Arc::unwrap_or_clone(block),
                    false,
                    execution_mode,
                    true,
                )?;
                total += 1;
            }
            return Ok(total);
        }
        let effective_fold_mpt = fold_batch_mpt
            && sole_state_handlers
                .as_ref()
                .is_some_and(|h| !h.is_full_state())
            && !needs_executed;
        let allow_simple_tx_fast_path = !profiling_enabled
            && !needs_executed
            && execution_mode == ExecutionMode::Auto
            && (sole_state_handlers.is_some() || batch_participants.is_empty());

        let item_count = items.len();
        let store = SystemSnapshotStore::for_block_batch(self.store(), commit_profiler, item_count);
        let mut state_advanced = false;
        let mut fallback_items: Option<Vec<NcspBatchItem>> = None;

        struct SyncFoldedSpanGuard {
            armed: Option<(
                Arc<crate::state_service::StateServiceCommitHandlers>,
                Option<Arc<dyn crate::services::StateStoreService>>,
            )>,
        }
        impl SyncFoldedSpanGuard {
            fn new() -> Self {
                Self { armed: None }
            }
            fn is_armed(&self) -> bool {
                self.armed.is_some()
            }
            fn arm(
                &mut self,
                handlers: Arc<crate::state_service::StateServiceCommitHandlers>,
                store: Option<Arc<dyn crate::services::StateStoreService>>,
            ) {
                self.armed = Some((handlers, store));
            }
            fn finish(mut self, committed: bool) {
                if let Some((handlers, store)) = self.armed.take() {
                    handlers.finish_folded_span(committed, store.as_deref());
                }
            }
        }
        impl Drop for SyncFoldedSpanGuard {
            fn drop(&mut self) {
                if let Some((handlers, store)) = self.armed.take() {
                    handlers.finish_folded_span(false, store.as_deref());
                }
            }
        }

        let result = (|| -> Result<usize, String> {
            let physical_batch_guard = if state_handlers
                .as_ref()
                .is_some_and(|h| h.is_async_pipeline_enabled())
            {
                PhysicalBatchGuard::enter(None)
            } else {
                PhysicalBatchGuard::enter(state_store.clone())
            };
            let flat_history_guard =
                FlatHistoryBatchGuard::enter(state_handlers.clone(), !fast_sync);
            let async_batch_guard = AsyncStateRootBatchGuard::enter(state_handlers.clone());
            let mut sync_folded_span_guard = SyncFoldedSpanGuard::new();

            let staged_state_root = {
                let batch = store
                    .block_batch()
                    .ok_or_else(|| "missing block batch".to_string())?;
                let cumulative = batch.cumulative_snapshot();
                let mut span_ctx: Option<EmptySpanBatchContext> = None;
                let mut trace_bw = BinaryWriter::with_capacity(256);
                let mut simple_fast_state: Option<SimpleTxFastState> = None;
                let mut empty_ran_since_simple = false;

                let mut state_root_session: Option<
                    crate::state_service::StateRootBatchSession<'_, '_>,
                > = if !effective_fold_mpt && let Some(handlers) = sole_state_handlers.as_ref() {
                    handlers.try_begin_batch_session(
                        &cumulative,
                        sole_state_store.clone(),
                        batch_first_height,
                    )
                } else {
                    None
                };
                // Synchronous MPT without a `StateRootBatchSession` (including archive
                // `full_state`, non-sole handlers, active profile/event sinks, deferred
                // catch-up, or root-horizon guards) stages folded spans into
                // `pending_state_root` without advancing `current_root` until physical
                // commit. Isolate multi-item batches containing `EmptySpan` before any
                // item runs so each item gets its own physical commit.
                if !effective_fold_mpt
                    && state_root_session.is_none()
                    && state_handlers
                        .as_ref()
                        .is_some_and(|h| !h.is_async_pipeline_enabled())
                    && items.len() > 1
                    && items
                        .iter()
                        .any(|item| matches!(item, NcspBatchItem::EmptySpan { .. }))
                {
                    fallback_items = Some(items);
                    return Ok(0);
                }
                let sole_async_handlers = if !effective_fold_mpt {
                    sole_state_handlers
                        .as_ref()
                        .filter(|h| state_root_session.is_none() && h.is_async_pipeline_enabled())
                } else {
                    None
                };
                let sole_async_need_reverse =
                    sole_async_handlers.is_some_and(|h| h.async_needs_reverse_changes());

                for item in items {
                    match item {
                        NcspBatchItem::EmptySpan {
                            start_height,
                            count,
                            end_block_hash,
                            traceable_headers,
                        } => {
                            if let Some(st) = simple_fast_state.as_mut() {
                                st.flush_deferred_writes(&cumulative, false)?;
                            }
                            if span_ctx.is_none() {
                                span_ctx = Some(EmptySpanBatchContext::load(
                                    settings,
                                    &cumulative,
                                    start_height,
                                )?);
                            }
                            let ctx = span_ctx.as_ref().expect("span_ctx initialized");
                            let end_height = start_height + count - 1;
                            let committee_mutated = if effective_fold_mpt
                                || state_handlers.is_none()
                            {
                                let mutated = apply_empty_span_to_snapshot(
                                    ctx,
                                    settings,
                                    &cumulative,
                                    &cumulative,
                                    &mut trace_bw,
                                    start_height,
                                    count,
                                    end_block_hash,
                                    traceable_headers.as_deref(),
                                )?;
                                batch.record_direct_committed_block();
                                mutated
                            } else {
                                let span_snap = batch.open_logical_snapshot();
                                let mutated = apply_empty_span_to_snapshot(
                                    ctx,
                                    settings,
                                    &span_snap,
                                    &cumulative,
                                    &mut trace_bw,
                                    start_height,
                                    count,
                                    end_block_hash,
                                    traceable_headers.as_deref(),
                                )?;
                                let span_changes = span_snap
                                    .extract_raw_changes_excluding_contracts(&[
                                    -4,
                                    crate::state_service::commit_handlers::STATE_ROOT_STORAGE_ID,
                                ]);
                                if let Some(session) = state_root_session.as_mut() {
                                    if !session
                                        .advance_block_changes(end_height, &span_changes, true)
                                        .map_err(|e| e.to_string())?
                                    {
                                        return Err(format!(
                                            "state-root batch session rejected empty span {start_height}..={end_height}"
                                        ));
                                    }
                                } else if let Some(handlers) = sole_async_handlers {
                                    handlers
                                        .stage_folded_span_changes(
                                            start_height,
                                            end_height,
                                            end_block_hash,
                                            &cumulative,
                                            span_changes,
                                        )
                                        .map_err(|e| e.to_string())?;
                                } else if let Some(ref handlers) = state_handlers {
                                    if handlers.is_async_pipeline_enabled() {
                                        handlers
                                            .stage_folded_span_changes(
                                                start_height,
                                                end_height,
                                                end_block_hash,
                                                &cumulative,
                                                span_changes,
                                            )
                                            .map_err(|e| e.to_string())?;
                                    } else {
                                        if sync_folded_span_guard.is_armed() {
                                            return Err(format!(
                                                "multiple sync folded spans in one physical batch at {start_height}..={end_height}"
                                            ));
                                        }
                                        let staged = handlers
                                            .stage_folded_span(
                                                start_height,
                                                end_height,
                                                end_block_hash,
                                                &span_snap,
                                                state_store.as_deref(),
                                            )
                                            .map_err(|e| e.to_string())?;
                                        if staged.is_some() {
                                            sync_folded_span_guard
                                                .arm(Arc::clone(handlers), state_store.clone());
                                        }
                                    }
                                }
                                batch.commit_logical_block(&span_snap)?;
                                mutated
                            };
                            if committee_mutated {
                                simple_fast_state = None;
                                empty_ran_since_simple = false;
                            } else {
                                empty_ran_since_simple = true;
                            }
                            state_advanced = true;
                        }
                        NcspBatchItem::Block(block) => {
                            let block_height = block.index();
                            let block_hash = block.hash();
                            if allow_simple_tx_fast_path
                                && !block.transactions.is_empty()
                                && block_height > 0
                                && SimpleTxFastState::is_block_script_candidate(&block)
                            {
                                if empty_ran_since_simple {
                                    if let Some(st) = simple_fast_state.as_mut() {
                                        let reusable = st.can_reuse_at_height(block_height)
                                            && st
                                                .invalidate_cached_gas_and_voter_state(&cumulative);
                                        if !reusable {
                                            simple_fast_state = None;
                                        }
                                    }
                                    empty_ran_since_simple = false;
                                }
                                if simple_fast_state.is_none() {
                                    simple_fast_state = SimpleTxFastState::try_init(
                                        &cumulative,
                                        &context.settings(),
                                        &self.native_services,
                                        &self.native_method_cache,
                                        block_height,
                                    )?;
                                }
                                if let Some(state) = simple_fast_state.as_mut() {
                                    if effective_fold_mpt || sole_state_handlers.is_none() {
                                        if state.apply_block_deferred(
                                            &cumulative,
                                            &self.native_services,
                                            &block,
                                            &block_hash,
                                            self.execution_stats.as_ref(),
                                            None,
                                        )? {
                                            batch.record_direct_committed_block();
                                            state_advanced = true;
                                            continue;
                                        }
                                        state.flush_deferred_writes(&cumulative, false)?;
                                    } else if let Some(session) = state_root_session.as_mut() {
                                        if state.apply_block_for_state_root_session(
                                            &cumulative,
                                            &self.native_services,
                                            session,
                                            &block,
                                            &block_hash,
                                            self.execution_stats.as_ref(),
                                            None,
                                        )? {
                                            batch.record_direct_committed_block();
                                            state_advanced = true;
                                            continue;
                                        }
                                        state.flush_deferred_writes(&cumulative, false)?;
                                    } else if let Some(handlers) = sole_async_handlers {
                                        if state.apply_block_for_async_pipeline(
                                            &cumulative,
                                            &self.native_services,
                                            handlers,
                                            sole_async_need_reverse,
                                            &block,
                                            &block_hash,
                                            self.execution_stats.as_ref(),
                                            None,
                                        )? {
                                            batch.record_direct_committed_block();
                                            state_advanced = true;
                                            continue;
                                        }
                                        state.flush_deferred_writes(&cumulative, false)?;
                                    }
                                }
                            }

                            if let Some(st) = simple_fast_state.as_mut() {
                                st.flush_deferred_writes(&cumulative, false)?;
                            }
                            batch_recorder.reset_for_next_block();
                            if effective_fold_mpt {
                                self.persist_block_with_store_and_resources_arc(
                                    block,
                                    false,
                                    execution_mode,
                                    &store,
                                    false,
                                    Some(&batch_recorder),
                                    Some(&[]),
                                    Some(&native_engine_pool),
                                )?;
                            } else if let Some(session) = state_root_session.as_mut()
                                && session.can_advance_height(block_height)
                            {
                                batch.arm_logical_mpt_changes_capture();
                                self.persist_block_with_store_and_resources_arc(
                                    block,
                                    false,
                                    execution_mode,
                                    &store,
                                    false,
                                    Some(&batch_recorder),
                                    Some(&[]),
                                    Some(&native_engine_pool),
                                )?;
                                let captured = batch.take_captured_logical_mpt_changes();
                                if !session
                                    .advance_block_changes(block_height, &captured, true)
                                    .map_err(|e| e.to_string())?
                                {
                                    return Err(format!(
                                        "state-root batch session rejected height {block_height}"
                                    ));
                                }
                            } else {
                                if sync_folded_span_guard.is_armed() {
                                    return Err(format!(
                                        "cannot persist block {block_height} after an uncommitted sync folded span in the same physical batch"
                                    ));
                                }
                                if let Some(session) = state_root_session.take() {
                                    session.finish_for_handoff().map_err(|e| e.to_string())?;
                                }
                                self.persist_block_with_store_and_resources_arc(
                                    block,
                                    false,
                                    execution_mode,
                                    &store,
                                    false,
                                    Some(&batch_recorder),
                                    Some(&batch_participants),
                                    Some(&native_engine_pool),
                                )?;
                            }
                            state_advanced = true;
                            let mask = batch.take_last_logical_native_writes_mask();
                            if (mask & POLICY_AND_NEO_MASK) != 0 {
                                span_ctx = None;
                            }
                            if (mask & !ALLOWED_FAST_NATIVE_MASK) != 0 {
                                simple_fast_state = None;
                            } else if let Some(st) = simple_fast_state.as_mut() {
                                let next_h = block_height.saturating_add(1);
                                let reusable = st.can_reuse_at_height(next_h)
                                    && st.invalidate_cached_gas_and_voter_state(&cumulative);
                                if !reusable {
                                    simple_fast_state = None;
                                }
                            }
                            empty_ran_since_simple = false;
                        }
                    }
                }

                if let Some(mut st) = simple_fast_state.take() {
                    st.flush_deferred_writes(&cumulative, true)?;
                }

                if effective_fold_mpt && let Some(ref handlers) = sole_state_handlers {
                    let staged = handlers
                        .stage_folded_span(
                            batch_first_height,
                            batch_last_height,
                            batch_last_hash,
                            &cumulative,
                            sole_state_store.as_deref(),
                        )
                        .map_err(|e| e.to_string())?;
                    if !handlers.is_async_pipeline_enabled() && staged.is_some() {
                        sync_folded_span_guard.arm(Arc::clone(handlers), sole_state_store.clone());
                    }
                }
                state_root_session
                    .take()
                    .map(|session| session.stage_and_detach().map_err(|e| e.to_string()))
                    .transpose()?
            };

            let finish_res = store.finish_block_batch();
            sync_folded_span_guard.finish(finish_res.is_ok());
            finish_res?;
            physical_batch_guard.commit();
            if let Some(staged_root) = staged_state_root {
                staged_root.commit();
            }
            flat_history_guard.commit();
            async_batch_guard.commit()?;
            context.ledger_handle().record_tip(batch_last_height);
            Ok(item_count)
        })();

        if let Some(items) = fallback_items {
            let mut total = 0usize;
            for item in items {
                total += self.persist_ncsp_mixed_batch(vec![item], false)?;
            }
            return Ok(total);
        }

        // NCSP package import does not publish per-block read-sets; drop any
        // collectors opened by `persist_block_with_store_and_resources_arc`.
        if self.state_reads.is_enabled() {
            self.state_reads
                .abort_range(batch_first_height, batch_last_height);
        }
        if result.is_err() {
            let _ = self.empty_fast_cache.lock().take();
            let _ = self.simple_tx_fast_cache.lock().take();
            if state_advanced {
                self.poison_persistence();
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_service::{AsyncStateRootConfig, StateServiceSettings};
    use neo_cryptography::ECPoint;
    use neo_primitives::constants::MAINNET_MAGIC;
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::{Block, Header, Witness};
    use neo_storage::persistence::providers::MemoryStoreProvider;

    fn make_empty_block(
        prev_hash: UInt256,
        index: u32,
        timestamp_ms: u64,
        next_consensus: UInt160,
    ) -> Block {
        let header = Header::from_parts(
            0,
            prev_hash,
            UInt256::zero(),
            timestamp_ms,
            u64::from(index) + 1,
            index,
            (index % 7) as u8,
            next_consensus,
            Witness::new(),
            None,
        );
        Block {
            header,
            transactions: Vec::new(),
        }
    }

    fn settings_without_hardforks(mut settings: ProtocolSettings) -> ProtocolSettings {
        settings.hardforks.clear();
        settings.network = MAINNET_MAGIC;
        settings
    }

    fn make_system_with_state_service(
        settings: ProtocolSettings,
        full_state: bool,
        async_mpt: bool,
    ) -> Arc<NeoSystem> {
        let provider: Arc<dyn neo_storage::persistence::StoreProvider> =
            Arc::new(MemoryStoreProvider::new());
        let state_settings = StateServiceSettings {
            full_state,
            path: String::new(),
            network: settings.network,
            auto_verify: false,
            max_find_result_items: 100,
            exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
        };
        let system =
            NeoSystem::new_with_state_service(settings, Some(provider), None, Some(state_settings))
                .expect("system");
        if async_mpt {
            system
                .enable_async_state_root_pipeline(AsyncStateRootConfig {
                    full_state,
                    journal_changesets: false,
                    ..Default::default()
                })
                .expect("enable async");
        }
        system
    }

    fn snapshot_contract_storage(system: &NeoSystem) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let store = system.store();
        let mut map = BTreeMap::new();
        for (k, v) in store.find(None, neo_storage::SeekDirection::Forward) {
            // Exclude LedgerContract (-4) block/hash history and StateService (i32::MIN) internals.
            if k.id != LedgerContract::ID && k.id != neo_execution::stateless::STATE_ROOT_STORAGE_ID
            {
                map.insert(k.to_array(), v.value_bytes().into_owned());
            }
        }
        map
    }

    fn state_root_at(system: &NeoSystem, height: u32) -> UInt256 {
        if let Some(handlers) = system.state_commit_handlers() {
            let _ = handlers
                .wait_until_height(height, std::time::Duration::from_secs(10))
                .expect("wait state root");
        }
        let cache = system.store_cache();
        crate::state_service::commit_handlers::read_state_root_record(&cache, height)
            .expect("read root")
            .expect("root exists")
            .root_hash
    }

    #[tokio::test]
    async fn closed_form_empty_span_matches_canonical_across_multiple_refreshes_sync_and_async() {
        for (full_state, async_mpt) in [(false, false), (false, true), (true, false), (true, true)]
        {
            let settings = settings_without_hardforks(ProtocolSettings::testnet());
            let canonical = make_system_with_state_service(settings.clone(), full_state, false);
            let folded = make_system_with_state_service(settings.clone(), full_state, async_mpt);

            let genesis = canonical.genesis_block();
            let mut prev = genesis.hash();
            let mut ts = genesis.header.timestamp();
            let next_cons = *genesis.header.next_consensus();
            let mut headers_and_hashes = Vec::new();
            for h in 1..=100u32 {
                ts += 15_000;
                let block = make_empty_block(prev, h, ts, next_cons);
                prev = block.hash();
                headers_and_hashes.push((block.header.clone(), prev));
                canonical.persist_block(block).expect("canonical persist");
            }

            folded
                .apply_closed_form_empty_span(1, 100, prev, Some(&headers_and_hashes))
                .expect("folded span");

            let canonical_root = state_root_at(&canonical, 100);
            let folded_root = state_root_at(&folded, 100);
            assert_eq!(
                folded_root, canonical_root,
                "StateRoot(100) mismatch for full_state={full_state}, async_mpt={async_mpt}"
            );
            assert_eq!(
                snapshot_contract_storage(&folded),
                snapshot_contract_storage(&canonical),
                "contract storage mismatch for full_state={full_state}, async_mpt={async_mpt}"
            );

            let ledger = LedgerContract::new();
            let fcache = folded.store_cache();
            assert_eq!(ledger.current_index(&fcache).expect("idx"), 100);
            assert_eq!(ledger.current_hash(&fcache).expect("hash"), prev);
            assert!(
                ledger
                    .get_block(
                        &fcache,
                        neo_execution::native::ledger_contract::HashOrIndex::Index(55)
                    )
                    .expect("get_block")
                    .is_some()
            );

            canonical.shutdown().await.expect("shutdown canonical");
            folded.shutdown().await.expect("shutdown folded");
        }
    }

    #[tokio::test]
    async fn closed_form_empty_span_matches_canonical_across_committee_turnover_pre_and_post_gorgon()
     {
        for gorgon_active in [false, true] {
            let mut settings = settings_without_hardforks(ProtocolSettings::testnet());
            if gorgon_active {
                settings.hardforks.insert(Hardfork::HfGorgon, 0);
            }
            let canonical = make_system_with_state_service(settings.clone(), false, false);
            let folded = make_system_with_state_service(settings.clone(), false, false);

            let candidate_pk: ECPoint =
                settings.standby_committee[settings.standby_committee.len() - 1].clone();
            let candidate_key = StorageKey::create_with_bytes(
                NeoToken::ID,
                33, // PREFIX_CANDIDATE
                candidate_pk.as_bytes(),
            );
            let candidate_val = neo_vm::BinarySerializer::serialize(
                &neo_vm::StackItem::from_struct(vec![
                    neo_vm::StackItem::from_bool(true),
                    neo_vm::StackItem::from_i64(50_000_000),
                ]),
                &neo_vm::ExecutionEngineLimits::default(),
            )
            .expect("serialize candidate");

            for sys in [&canonical, &folded] {
                let tx = StoreTransaction::from_snapshot_with_config(
                    sys.store().snapshot(),
                    DataCacheConfig::default(),
                );
                tx.cache()
                    .data_cache()
                    .try_add(
                        candidate_key.clone(),
                        StorageItem::from_bytes(candidate_val.clone()),
                    )
                    .expect("seed candidate");
                tx.commit().expect("commit candidate");
            }

            let genesis = canonical.genesis_block();
            let mut prev = genesis.hash();
            let mut ts = genesis.header.timestamp();
            let next_cons = *genesis.header.next_consensus();

            for h in 1..=5u32 {
                ts += 15_000;
                let block = make_empty_block(prev, h, ts, next_cons);
                prev = block.hash();
                canonical.persist_block(block.clone()).expect("canon 1..=5");
                folded.persist_block(block).expect("fold 1..=5");
            }

            for h in 6..=50u32 {
                ts += 15_000;
                let block = make_empty_block(prev, h, ts, next_cons);
                prev = block.hash();
                canonical.persist_block(block).expect("canon 6..=50");
            }
            folded
                .apply_closed_form_empty_span(6, 45, prev, None)
                .expect("folded 6..=50");

            assert_eq!(
                state_root_at(&folded, 50),
                state_root_at(&canonical, 50),
                "StateRoot(50) mismatch with gorgon_active={gorgon_active}"
            );
            assert_eq!(
                snapshot_contract_storage(&folded),
                snapshot_contract_storage(&canonical),
                "contract storage mismatch with gorgon_active={gorgon_active}"
            );

            canonical.shutdown().await.expect("shutdown canonical");
            folded.shutdown().await.expect("shutdown folded");
        }
    }

    #[tokio::test]
    async fn closed_form_empty_span_rejects_hardfork_activation_height() {
        let mut settings = settings_without_hardforks(ProtocolSettings::testnet());
        settings.hardforks.insert(Hardfork::HfCockatrice, 10);
        let sys = make_system_with_state_service(settings, false, false);
        let err = sys
            .apply_closed_form_empty_span(1, 20, UInt256::from([1u8; 32]), None)
            .expect_err("must reject span crossing hardfork");
        assert!(err.contains("hardfork"), "unexpected error: {err}");
        sys.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn empty_span_mixed_batch_matches_canonical_sync_and_async_with_and_without_folding() {
        for (fold_batch_mpt, async_mpt) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            let settings = settings_without_hardforks(ProtocolSettings::testnet());
            let canonical = make_system_with_state_service(settings.clone(), false, false);
            let batched = make_system_with_state_service(settings.clone(), false, async_mpt);

            let genesis = canonical.genesis_block();
            let mut prev = genesis.hash();
            let mut ts = genesis.header.timestamp();
            let next_cons = *genesis.header.next_consensus();

            let mut all_blocks = Vec::new();
            for h in 1..=60u32 {
                ts += 15_000;
                let block = make_empty_block(prev, h, ts, next_cons);
                prev = block.hash();
                canonical.persist_block(block.clone()).expect("canon");
                all_blocks.push((block, prev));
            }

            // Interleave EmptySpan(1..=19), Block(20), EmptySpan(21..=41), Block(42), EmptySpan(43..=60)
            // in ONE atomic MDBX batch transaction!
            let items = vec![
                NcspBatchItem::EmptySpan {
                    start_height: 1,
                    count: 19,
                    end_block_hash: all_blocks[18].1,
                    traceable_headers: Some(
                        all_blocks[0..19]
                            .iter()
                            .map(|(b, h)| (b.header.clone(), *h))
                            .collect(),
                    ),
                },
                NcspBatchItem::Block(Arc::new(all_blocks[19].0.clone())),
                NcspBatchItem::EmptySpan {
                    start_height: 21,
                    count: 21,
                    end_block_hash: all_blocks[40].1,
                    traceable_headers: None,
                },
                NcspBatchItem::Block(Arc::new(all_blocks[41].0.clone())),
                NcspBatchItem::EmptySpan {
                    start_height: 43,
                    count: 18,
                    end_block_hash: all_blocks[59].1,
                    traceable_headers: Some(
                        all_blocks[42..60]
                            .iter()
                            .map(|(b, h)| (b.header.clone(), *h))
                            .collect(),
                    ),
                },
            ];
            let applied = batched
                .persist_ncsp_mixed_batch(items, fold_batch_mpt)
                .expect("mixed batch");
            assert_eq!(applied, 5);

            assert_eq!(
                state_root_at(&batched, 60),
                state_root_at(&canonical, 60),
                "StateRoot(60) mismatch for fold_batch_mpt={fold_batch_mpt}, async_mpt={async_mpt}"
            );
            assert_eq!(
                snapshot_contract_storage(&batched),
                snapshot_contract_storage(&canonical),
                "contract storage mismatch for fold_batch_mpt={fold_batch_mpt}, async_mpt={async_mpt}"
            );

            canonical.shutdown().await.expect("shutdown canonical");
            batched.shutdown().await.expect("shutdown batched");
        }
    }

    #[tokio::test]
    async fn empty_span_mixed_batch_invalidates_simple_fast_state_across_committee_turnover() {
        use neo_cryptography::MerkleTree;
        use neo_execution::{NativeContract, NativeHelpers};
        use neo_primitives::{CallFlags, WitnessScope};
        use neo_protocol::payloads::{Signer, Transaction, Witness};
        use neo_vm::{OpCode, ScriptBuilder};

        fn gas_transfer_tx(
            gas_hash: UInt160,
            from: UInt160,
            to: UInt160,
            amount: i64,
            nonce: u32,
            network_fee: i64,
        ) -> Transaction {
            let mut sb = ScriptBuilder::new();
            sb.emit_opcode(OpCode::PUSHNULL);
            sb.emit_push_int(amount);
            sb.emit_push(&to.to_bytes());
            sb.emit_push(&from.to_bytes());
            sb.emit_push_int(4);
            sb.emit_opcode(OpCode::PACK);
            sb.emit_push_int(CallFlags::ALL.bits() as i64);
            sb.emit_push(b"transfer");
            sb.emit_push(&gas_hash.to_bytes());
            sb.emit_syscall("System.Contract.Call").expect("syscall");
            sb.emit_opcode(OpCode::ASSERT);

            let mut tx = Transaction::new();
            tx.set_nonce(nonce);
            tx.set_system_fee(10_000_000);
            tx.set_network_fee(network_fee);
            tx.set_valid_until_block(200);
            tx.set_signers(vec![Signer::new(from, WitnessScope::CALLED_BY_ENTRY)]);
            tx.set_witnesses(vec![Witness::new()]);
            tx.set_script(sb.to_array());
            tx
        }

        fn make_tx_block(
            prev_hash: UInt256,
            index: u32,
            timestamp_ms: u64,
            next_consensus: UInt160,
            txs: Vec<Transaction>,
        ) -> Block {
            let tx_hashes: Vec<UInt256> = txs.iter().map(|t| t.try_hash().expect("hash")).collect();
            let merkle = MerkleTree::compute_root(&tx_hashes).unwrap_or_else(UInt256::zero);
            let header = Header::from_parts(
                0,
                prev_hash,
                merkle,
                timestamp_ms,
                u64::from(index) + 1,
                index,
                0,
                next_consensus,
                Witness::new(),
                None,
            );
            Block {
                header,
                transactions: txs,
            }
        }

        for fold_batch_mpt in [true, false] {
            let settings = settings_without_hardforks(ProtocolSettings::testnet());
            let canonical = make_system_with_state_service(settings.clone(), false, false);
            let batched = make_system_with_state_service(settings.clone(), false, false);

            let bft = NativeHelpers::get_bft_address(&settings.standby_validators());
            let recipient = UInt160::from_bytes(&[0x42; 20]).expect("recipient");
            let gas_hash = GasToken::new().hash();

            // Promote the standby member at the tail into committee slot 0 (validator!) on
            // the next `% committee_count == 0` refresh so both committee and validator sets change.
            let candidate_pk: ECPoint =
                settings.standby_committee[settings.standby_committee.len() - 1].clone();
            let candidate_key = StorageKey::create_with_bytes(
                NeoToken::ID,
                33, // PREFIX_CANDIDATE
                candidate_pk.as_bytes(),
            );
            let candidate_val = neo_vm::BinarySerializer::serialize(
                &neo_vm::StackItem::from_struct(vec![
                    neo_vm::StackItem::from_bool(true),
                    neo_vm::StackItem::from_i64(50_000_000),
                ]),
                &neo_vm::ExecutionEngineLimits::default(),
            )
            .expect("serialize candidate");

            let bft_gas_key = GasToken::account_key(&bft);
            let bft_gas_val = {
                let (buf, len) = GasToken::encode_account_state_i128_fast(100_000_000_000);
                StorageItem::from_bytes(buf[..len].to_vec())
            };

            for sys in [&canonical, &batched] {
                let tx = StoreTransaction::from_snapshot_with_config(
                    sys.store().snapshot(),
                    DataCacheConfig::default(),
                );
                let cache = tx.cache().data_cache();
                cache
                    .try_add(
                        candidate_key.clone(),
                        StorageItem::from_bytes(candidate_val.clone()),
                    )
                    .expect("seed candidate");
                if cache.try_get_uncached(&bft_gas_key).is_some() {
                    cache
                        .try_update(bft_gas_key.clone(), bft_gas_val.clone())
                        .expect("update bft gas");
                } else {
                    cache
                        .try_add(bft_gas_key.clone(), bft_gas_val.clone())
                        .expect("seed bft gas");
                }
                tx.commit().expect("commit seed");
            }

            let genesis = canonical.genesis_block();
            let mut prev = genesis.hash();
            let mut ts = genesis.header.timestamp();
            let next_cons = *genesis.header.next_consensus();

            // Block 1: plain GasToken.transfer initializing SimpleTxFastState on old committee/validators.
            ts += 15_000;
            let b1 = make_tx_block(
                prev,
                1,
                ts,
                next_cons,
                vec![gas_transfer_tx(gas_hash, bft, recipient, 1_000, 1, 500_000)],
            );
            prev = b1.hash();
            canonical.persist_block(b1.clone()).expect("canon b1");

            // Blocks 2..=25: empty span crossing committee refresh at height 21 (`!committee_unchanged`).
            let mut span_blocks = Vec::new();
            for h in 2..=25u32 {
                ts += 15_000;
                let block = make_empty_block(prev, h, ts, next_cons);
                prev = block.hash();
                canonical.persist_block(block.clone()).expect("canon empty");
                span_blocks.push((block, prev));
            }
            let span_end_hash = prev;

            // Block 26: plain GasToken.transfer with non-zero network fee AFTER turnover.
            ts += 15_000;
            let b26 = make_tx_block(
                prev,
                26,
                ts,
                next_cons,
                vec![gas_transfer_tx(gas_hash, bft, recipient, 2_000, 2, 750_000)],
            );
            let _ = b26.hash();
            canonical.persist_block(b26.clone()).expect("canon b26");

            // Run all of 1..=26 inside ONE `persist_ncsp_mixed_batch`.
            let items = vec![
                NcspBatchItem::Block(Arc::new(b1)),
                NcspBatchItem::EmptySpan {
                    start_height: 2,
                    count: 24,
                    end_block_hash: span_end_hash,
                    traceable_headers: Some(
                        span_blocks
                            .iter()
                            .map(|(b, h)| (b.header.clone(), *h))
                            .collect(),
                    ),
                },
                NcspBatchItem::Block(Arc::new(b26)),
            ];
            let applied = batched
                .persist_ncsp_mixed_batch(items, fold_batch_mpt)
                .expect("mixed batch turnover");
            assert_eq!(applied, 3);

            assert_eq!(
                state_root_at(&batched, 26),
                state_root_at(&canonical, 26),
                "StateRoot(26) mismatch after committee turnover (fold_batch_mpt={fold_batch_mpt})"
            );
            assert_eq!(
                snapshot_contract_storage(&batched),
                snapshot_contract_storage(&canonical),
                "contract storage mismatch after committee turnover (fold_batch_mpt={fold_batch_mpt})"
            );

            canonical.shutdown().await.expect("shutdown canonical");
            batched.shutdown().await.expect("shutdown batched");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn zero_delta_voter_reward_matches_canonical() {
        let settings = settings_without_hardforks(ProtocolSettings::testnet());
        let canonical = make_system_with_state_service(settings.clone(), false, false);
        let batched = make_system_with_state_service(settings.clone(), false, false);

        let member_pk: ECPoint = settings.standby_committee[0].clone();
        let candidate_key = StorageKey::create_with_bytes(
            NeoToken::ID,
            33, // PREFIX_CANDIDATE
            member_pk.as_bytes(),
        );
        let candidate_val = neo_vm::BinarySerializer::serialize(
            &neo_vm::StackItem::from_struct(vec![
                neo_vm::StackItem::from_bool(true),
                neo_vm::StackItem::from_i64(50_000_000),
            ]),
            &neo_vm::ExecutionEngineLimits::default(),
        )
        .expect("serialize candidate");
        let gas_per_block_key = StorageKey::create_with_bytes(
            NeoToken::ID,
            29, // PREFIX_GAS_PER_BLOCK
            &0u32.to_be_bytes(),
        );

        for sys in [&canonical, &batched] {
            let tx = StoreTransaction::from_snapshot_with_config(
                sys.store().snapshot(),
                DataCacheConfig::default(),
            );
            let cache = tx.cache().data_cache();
            cache
                .try_add(
                    candidate_key.clone(),
                    StorageItem::from_bytes(candidate_val.clone()),
                )
                .expect("seed candidate");
            cache
                .try_update(gas_per_block_key.clone(), StorageItem::from_bytes(vec![]))
                .expect("set gas_per_block = 0");
            tx.commit().expect("commit seed");
        }

        let genesis = canonical.genesis_block();
        let mut prev = genesis.hash();
        let mut ts = genesis.header.timestamp();
        let next_cons = *genesis.header.next_consensus();

        let mut span_blocks = Vec::new();
        for h in 1..=25u32 {
            ts += 15_000;
            let block = make_empty_block(prev, h, ts, next_cons);
            prev = block.hash();
            canonical.persist_block(block.clone()).expect("canon empty");
            span_blocks.push((block, prev));
        }
        let end_hash = prev;
        let headers: Vec<_> = span_blocks
            .iter()
            .map(|(b, h)| (b.header.clone(), *h))
            .collect();
        batched
            .apply_closed_form_empty_span(1, 25, end_hash, Some(&headers))
            .expect("empty span");

        let reward_key = StorageKey::create_with_bytes(
            NeoToken::ID,
            23, // PREFIX_VOTER_REWARD_PER_COMMITTEE
            member_pk.as_bytes(),
        );
        assert!(
            canonical.store().try_get(&reward_key).is_some(),
            "canonical must materialize zero-delta voter reward key"
        );
        assert_eq!(
            batched.store().try_get(&reward_key).map(|i| i.to_value()),
            canonical.store().try_get(&reward_key).map(|i| i.to_value()),
        );
        assert_eq!(state_root_at(&batched, 25), state_root_at(&canonical, 25));
        assert_eq!(
            snapshot_contract_storage(&batched),
            snapshot_contract_storage(&canonical)
        );
        canonical.shutdown().await.expect("shutdown canonical");
        batched.shutdown().await.expect("shutdown batched");
    }
}
