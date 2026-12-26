//! Direct deterministic native execution fast path for empty blocks inside
//! `NeoSystem::persist_block_batch`.
//!
//! Covers transaction-free blocks at `height > 0` that do not trigger a
//! committee refresh, hardfork activation, receipt capture, profiling, or
//! pending temporary-storage expiration sweep.

use neo_execution::ledger::ApplicationExecuted;
use neo_execution::{
    ContractManagement, GasToken, LedgerContract, NativeContract as _, NeoToken, TemporaryStorage,
};
use neo_primitives::{TriggerType, UInt160, UInt256};
use neo_protocol::payloads::Block;
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::persistence::data_cache::RawWriteArena;
use neo_storage::persistence::{PersistenceDataCache, ReadOnlyStoreGeneric, Store};
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{NotifyEventArgs, StackItem, VmState};
use std::sync::Arc;

pub(super) struct EmptyBatchFastState {
    settings: Arc<ProtocolSettings>,
    config_hardfork_heights: [Option<u32>; Hardfork::COUNT],
    policy_hardfork_heights: [Option<u32>; Hardfork::COUNT],
    last_config_managed_height: Option<u32>,
    activation_heights: Vec<u32>,
    max_activation_height: u32,
    gorgon_enabled_at_init: bool,
    temp_storage_checked: bool,
    committee_script_hashes: Vec<UInt160>,
    committee_raw_account_keys: Vec<[u8; 4 + 1 + neo_primitives::UINT160_SIZE]>,
    committee_balances: Vec<Option<i128>>,
    committee_prev_raw: Vec<Option<Option<Vec<u8>>>>,
    dirty_committee_balances: Vec<bool>,
    total_supply: Option<i128>,
    total_supply_prev_raw: Option<Option<Vec<u8>>>,
    dirty_total_supply: bool,
    committee_reward: i128,
    temp_storage_empty: bool,
    can_fast_refresh_committee: bool,
    committee_refresh_key: StorageKey,
    committee_refresh_raw_key: Vec<u8>,
    committee_refresh_prev_raw: Option<Option<Vec<u8>>>,
    encoded_committee: Vec<u8>,
    skip_committee_write: bool,
    dirty_committee_refresh: bool,
    voter_rewards: Vec<(StorageKey, Vec<u8>, i128, Option<i128>)>,
    voter_prev_raw: Vec<Option<Option<Vec<u8>>>>,
    dirty_voter_rewards: bool,
    last_current_block: Option<(UInt256, u32)>,
    /// Grouped strictly-ascending `0x09` (`PREFIX_BLOCK_HASH`) entries for O(1) RocksDB
    /// `InsertWithHint` splicing and zero per-block heap allocations.
    pending_block_hash_arena: RawWriteArena,
    /// Grouped `0x05` (`PREFIX_BLOCK`) trimmed block payloads, de-interleaved from `0x09`.
    pending_block_body_arena: RawWriteArena,
    /// Reusable block header serializer eliminating per-block `Vec<u8>` allocations.
    block_writer: neo_primitives::codec::BinaryWriter,
    ledger: LedgerContract,
    gas: GasToken,
}

/// Cross-block fast-path cache for contiguous empty blocks persisted via
/// `NeoSystem::persist_block` or `NeoSystem::persist_block_batch`.
///
/// Keyed by `(expected_height, expected_prev_hash)` and invalidated whenever
/// any canonical or non-empty persistence path runs, or whenever a block does
/// not match the expected contiguous tip or crosses a hardfork activation height.
pub(crate) struct SingleEmptyFastCache {
    expected_height: u32,
    expected_prev_hash: UInt256,
    store_generation: u64,
    state: EmptyBatchFastState,
    scratch_puts: RawWriteArena,
    scratch_deletes: Vec<Vec<u8>>,
}

impl SingleEmptyFastCache {
    pub(super) fn from_state(
        state: EmptyBatchFastState,
        last_height: u32,
        last_hash: UInt256,
        store_generation: u64,
    ) -> Self {
        Self {
            expected_height: last_height.saturating_add(1),
            expected_prev_hash: last_hash,
            store_generation,
            state,
            scratch_puts: RawWriteArena::new(),
            scratch_deletes: Vec::new(),
        }
    }

    pub(super) fn set_store_generation(&mut self, store_generation: u64) {
        self.store_generation = store_generation;
    }

    pub(super) fn into_state(self) -> EmptyBatchFastState {
        self.state
    }

    pub(super) fn matches(&self, block: &Block, store_generation: u64) -> bool {
        self.store_generation != 0
            && self.store_generation == store_generation
            && self.expected_height == block.index()
            && self.expected_prev_hash == *block.header.prev_hash()
            && self.state.can_reuse_for_range(block.index(), block.index())
            && self.state.can_handle_block(block)
    }

    pub(super) fn matches_for_batch(
        &self,
        first_block: &Block,
        max_height: u32,
        store_generation: u64,
    ) -> bool {
        self.store_generation != 0
            && self.store_generation == store_generation
            && self.expected_height == first_block.index()
            && self.expected_prev_hash == *first_block.header.prev_hash()
            && self
                .state
                .can_reuse_for_range(first_block.index(), max_height)
            && self.state.can_handle_block(first_block)
    }

    pub(super) fn try_init_for_block(
        snapshot: &PersistenceDataCache,
        settings: Arc<ProtocolSettings>,
        block: &Block,
    ) -> Option<Self> {
        let height = block.index();
        let mut state = EmptyBatchFastState::try_init(snapshot, settings, height, height)?;
        if !state.can_handle_block(block) {
            return None;
        }
        state.preload_cached_balances_and_rewards(snapshot);
        Some(Self {
            expected_height: height,
            expected_prev_hash: *block.header.prev_hash(),
            store_generation: 0,
            state,
            scratch_puts: RawWriteArena::new(),
            scratch_deletes: Vec::new(),
        })
    }

    /// Directly commits an eligible contiguous empty block to `store` without
    /// opening a `StoreSnapshot`, `StoreTransaction`, or `PersistenceDataCache`
    /// whenever `store_generation` proves no external writes occurred and all
    /// required balances/rewards are already cached in memory.
    pub(super) fn try_apply_direct_to_store(
        &mut self,
        store: &dyn Store,
        block: &Block,
        block_hash: &UInt256,
        capture_receipts: bool,
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        if !store.supports_direct_commit() || !self.matches(block, store.state_generation()) {
            return Ok(None);
        }
        let Some(prepared) = self
            .state
            .prepare_block_state_updates_cached(block.index())?
        else {
            return Ok(None);
        };
        let raw_puts = self
            .state
            .encode_direct_single_block_raw_writes(prepared, block, block_hash)?;
        let commit_result = if store.supports_owned_raw_commit() {
            store.commit_tracked_and_owned_raw_entries(&mut [], raw_puts, None)
        } else {
            store.commit_tracked_and_raw_entries(&mut [], &raw_puts, None)
        };
        let Some(commit_result) = commit_result else {
            return Ok(None);
        };
        commit_result.map_err(|error| error.to_string())?;
        self.state.commit_prepared_state(prepared, false);
        self.expected_height = block.index().saturating_add(1);
        self.expected_prev_hash = *block_hash;
        self.store_generation = store.state_generation();
        if !capture_receipts {
            return Ok(Some(Vec::new()));
        }
        let reward_account = self.state.committee_script_hashes[prepared.reward_index];
        Ok(Some(self.state.build_receipts(&reward_account)))
    }

    /// Directly commits an eligible contiguous empty block together with its
    /// pruned `PathTrie` (`full_state = false`) state-root update in a single
    /// atomic `commit_owned_entry_changes` call — bypassing `StoreSnapshot`,
    /// `StoreTransaction`, and `PersistenceDataCache` entirely.
    pub(super) fn try_apply_direct_with_state_service(
        &mut self,
        store: &dyn Store,
        handlers: &crate::state_service::StateServiceCommitHandlers,
        state_store: Option<Arc<dyn crate::state_service::StateStoreService>>,
        block: &Block,
        block_hash: &UInt256,
        capture_receipts: bool,
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        if !store.supports_direct_commit()
            || !store.supports_raw_arena_commit()
            || !self.matches(block, store.state_generation())
        {
            return Ok(None);
        }
        let Some(prepared) = self
            .state
            .prepare_block_state_updates_cached(block.index())?
        else {
            return Ok(None);
        };
        if !self.state.has_prev_raw_for(prepared) {
            return Ok(None);
        }

        let extra = if prepared.next_balance.is_some() && prepared.next_supply.is_some() {
            2
        } else {
            0
        } + if prepared.is_refresh {
            usize::from(!self.state.skip_committee_write) + self.state.voter_rewards.len()
        } else {
            0
        };
        let mut contract_entries: Vec<(Vec<u8>, Vec<u8>, Option<Vec<u8>>)> =
            Vec::with_capacity(extra);
        let mut new_acct_bytes: Option<Vec<u8>> = None;
        let mut new_supply_bytes: Option<Vec<u8>> = None;
        if let (Some(new_balance), Some(new_supply)) = (prepared.next_balance, prepared.next_supply)
        {
            let (acct_val, acct_len) = GasToken::encode_account_state_i128_fast(new_balance);
            let acct_vec = acct_val[..acct_len].to_vec();
            let prev_acct = self.state.committee_prev_raw[prepared.reward_index]
                .as_ref()
                .and_then(Clone::clone);
            contract_entries.push((
                self.state.committee_raw_account_keys[prepared.reward_index].to_vec(),
                acct_vec.clone(),
                prev_acct,
            ));
            new_acct_bytes = Some(acct_vec);

            let (supply_val, supply_len) = GasToken::encode_i128_signed_le(new_supply);
            let supply_vec = supply_val[..supply_len].to_vec();
            let prev_supply = self
                .state
                .total_supply_prev_raw
                .as_ref()
                .and_then(Clone::clone);
            contract_entries.push((
                GasToken::raw_total_supply_key().to_vec(),
                supply_vec.clone(),
                prev_supply,
            ));
            new_supply_bytes = Some(supply_vec);
        }
        let mut new_voter_bytes: Vec<Vec<u8>> = Vec::new();
        if prepared.is_refresh {
            if !self.state.skip_committee_write {
                let prev_committee = self
                    .state
                    .committee_refresh_prev_raw
                    .as_ref()
                    .and_then(Clone::clone);
                contract_entries.push((
                    self.state.committee_refresh_raw_key.clone(),
                    self.state.encoded_committee.clone(),
                    prev_committee,
                ));
            }
            new_voter_bytes.reserve(self.state.voter_rewards.len());
            for (idx, (_, raw_key, delta, cached)) in self.state.voter_rewards.iter().enumerate() {
                let (buf, len) = GasToken::encode_i128_signed_le(
                    cached.expect("preloaded voter reward") + *delta,
                );
                let val_vec = buf[..len].to_vec();
                let prev_voter = self.state.voter_prev_raw[idx]
                    .as_ref()
                    .and_then(Clone::clone);
                new_voter_bytes.push(val_vec.clone());
                contract_entries.push((raw_key.clone(), val_vec, prev_voter));
            }
        }
        if contract_entries.len() > 1 {
            contract_entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        }

        let mut reverse_changes = Vec::with_capacity(contract_entries.len());
        let mut contract_mutations: Vec<(&[u8], Option<&[u8]>)> =
            Vec::with_capacity(contract_entries.len());
        for (key, new_val, prev_val) in &contract_entries {
            contract_mutations.push((key.as_slice(), Some(new_val.as_slice())));
            reverse_changes.push((key.clone(), prev_val.clone()));
        }
        if reverse_changes.len() > 1 {
            reverse_changes.reverse();
        }

        self.scratch_puts.clear();
        self.scratch_deletes.clear();
        let Some(direct_commit) = handlers
            .stage_direct_pruned_block(
                block.index(),
                &contract_mutations,
                reverse_changes,
                state_store,
                &mut self.scratch_puts,
                &mut self.scratch_deletes,
            )
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };

        let ((raw_hash_key, raw_hash_val), (raw_block_key, raw_block_val)) = self
            .state
            .ledger
            .encode_empty_block_raw_entries(&block.header, block_hash)
            .map_err(|error| error.to_string())?;
        let (raw_cur_key, raw_cur_val) = self
            .state
            .ledger
            .encode_current_block_raw_entry(block_hash, block.index())
            .map_err(|error| error.to_string())?;
        self.scratch_puts.push(&raw_hash_key, &raw_hash_val);
        self.scratch_puts.push(&raw_block_key, &raw_block_val);
        self.scratch_puts.push(&raw_cur_key, &raw_cur_val);
        for (key, new_val, _) in contract_entries {
            self.scratch_puts.push(&key, &new_val);
        }

        let Some(commit_result) =
            store.commit_raw_arena_and_deletes(&self.scratch_puts, &self.scratch_deletes, None)
        else {
            return Ok(None);
        };
        commit_result.map_err(|error| error.to_string())?;
        direct_commit.commit();

        if let Some(acct_vec) = new_acct_bytes {
            self.state.committee_prev_raw[prepared.reward_index] = Some(Some(acct_vec));
        }
        if let Some(supply_vec) = new_supply_bytes {
            self.state.total_supply_prev_raw = Some(Some(supply_vec));
        }
        if prepared.is_refresh {
            if !self.state.skip_committee_write {
                self.state.committee_refresh_prev_raw =
                    Some(Some(self.state.encoded_committee.clone()));
            }
            for (idx, val_vec) in new_voter_bytes.into_iter().enumerate() {
                self.state.voter_prev_raw[idx] = Some(Some(val_vec));
            }
        }
        self.state
            .commit_prepared_state_inner(prepared, false, true);
        self.expected_height = block.index().saturating_add(1);
        self.expected_prev_hash = *block_hash;
        self.store_generation = store.state_generation();
        if !capture_receipts {
            return Ok(Some(Vec::new()));
        }
        let reward_account = self.state.committee_script_hashes[prepared.reward_index];
        Ok(Some(self.state.build_receipts(&reward_account)))
    }

    pub(super) fn apply_block_writes_with_receipts(
        &mut self,
        snapshot: &PersistenceDataCache,
        block: &Block,
        block_hash: &UInt256,
        capture_receipts: bool,
        raw_ledger: bool,
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        let receipts = self.state.apply_block_writes_with_receipts(
            snapshot,
            block,
            block_hash,
            capture_receipts,
            raw_ledger,
            false,
        )?;
        if receipts.is_some() {
            self.expected_height = block.index().saturating_add(1);
            self.expected_prev_hash = *block_hash;
        }
        Ok(receipts)
    }
}

#[derive(Clone, Copy)]
struct PreparedBlockUpdates {
    is_refresh: bool,
    reward_index: usize,
    next_balance: Option<i128>,
    next_supply: Option<i128>,
}

/// Number of multiples of `modulus` inside the inclusive range `[start, end]`.
///
/// Returns `0` for an empty range (`start > end`). `start == 0` counts height 0
/// itself, which `NeoToken::should_refresh_committee_at(0, _)` also reports as a
/// refresh height; every caller rejects `start == 0` before reaching here.
fn count_multiples_in_range(modulus: u32, start: u32, end: u32) -> u64 {
    if start > end {
        return 0;
    }
    let up_to_end = u64::from(end / modulus);
    if start == 0 {
        return up_to_end + 1;
    }
    up_to_end - u64::from((start - 1) / modulus)
}

/// Number of heights inside the inclusive range `[start, end]` whose
/// `height % modulus` equals `remainder`.
///
/// Returns `0` for an empty range (`start > end`).
fn count_heights_with_remainder(start: u32, end: u32, modulus: u32, remainder: u32) -> u64 {
    if start > end {
        return 0;
    }
    let total = u64::from(end - start) + 1;
    let base = total / u64::from(modulus);
    let extra = total % u64::from(modulus);
    let offset = (u64::from(remainder) + u64::from(modulus) - u64::from(start % modulus))
        % u64::from(modulus);
    base + u64::from(offset < extra)
}

impl EmptyBatchFastState {
    pub(super) fn try_init(
        snapshot: &PersistenceDataCache,
        settings: Arc<ProtocolSettings>,
        start_height: u32,
        max_height: u32,
    ) -> Option<Self> {
        if start_height == 0
            || settings.committee_members_count() == 0
            || GasToken::has_watched_account()
        {
            return None;
        }
        if !ContractManagement::new().defaults_present_in_snapshot(snapshot) {
            return None;
        }

        let tables = super::fast_path_kernel::HardforkTables::load(&settings, snapshot);
        let config_hardfork_heights = tables.config;
        let policy_hardfork_heights = tables.policy;
        let last_config_managed_height = tables.last_config_managed;

        let neo = NeoToken::new();
        if neo.has_gas_per_block_record_after(snapshot, start_height) {
            return None;
        }
        let gas_per_block =
            neo.get_gas_per_block_snapshot(snapshot, start_height.saturating_add(1));
        let committee_reward = NeoToken::committee_reward_i128(&gas_per_block)?;
        if committee_reward < 0 {
            return None;
        }

        let committee_script_hashes = neo
            .committee_script_hashes_snapshot(snapshot, &settings)
            .ok()?;
        if committee_script_hashes.is_empty()
            || committee_script_hashes.len() != settings.committee_members_count()
        {
            return None;
        }
        let committee_raw_account_keys = committee_script_hashes
            .iter()
            .map(GasToken::raw_account_key)
            .collect();

        let member_count = committee_script_hashes.len();
        let mut state = Self {
            settings,
            config_hardfork_heights,
            policy_hardfork_heights,
            last_config_managed_height,
            activation_heights: Vec::new(),
            max_activation_height: 0,
            gorgon_enabled_at_init: false,
            temp_storage_checked: false,
            committee_balances: vec![None; member_count],
            committee_prev_raw: vec![None; member_count],
            dirty_committee_balances: vec![false; member_count],
            committee_script_hashes,
            committee_raw_account_keys,
            total_supply: None,
            total_supply_prev_raw: None,
            dirty_total_supply: false,
            committee_reward,
            temp_storage_empty: true,
            can_fast_refresh_committee: false,
            committee_refresh_key: StorageKey::create(0, 0),
            committee_refresh_raw_key: Vec::new(),
            committee_refresh_prev_raw: None,
            encoded_committee: Vec::new(),
            skip_committee_write: false,
            dirty_committee_refresh: false,
            voter_rewards: Vec::new(),
            voter_prev_raw: Vec::new(),
            dirty_voter_rewards: false,
            last_current_block: None,
            pending_block_hash_arena: RawWriteArena::new(),
            pending_block_body_arena: RawWriteArena::new(),
            block_writer: neo_primitives::codec::BinaryWriter::with_capacity(192),
            ledger: LedgerContract::new(),
            gas: GasToken::new(),
        };
        let activation_heights = tables.collect_activation_heights();
        state.max_activation_height = activation_heights.iter().copied().max().unwrap_or(0);
        state.activation_heights = activation_heights;

        if state.is_hardfork_enabled_at(Hardfork::HfHuyao, max_height) {
            state.temp_storage_empty = !TemporaryStorage::has_any_valid_till_entries(snapshot);
            state.temp_storage_checked = true;
        }

        let gorgon_start = state.is_hardfork_enabled_at(Hardfork::HfGorgon, start_height);
        let gorgon_end = state.is_hardfork_enabled_at(Hardfork::HfGorgon, max_height);
        state.gorgon_enabled_at_init = gorgon_start;
        if gorgon_start == gorgon_end
            && let Ok(Some(plan)) = neo.committee_refresh_plan_snapshot(
                snapshot,
                &state.settings,
                &gas_per_block,
                gorgon_start,
            )
            && plan.committee_unchanged
            && plan.script_hashes == state.committee_script_hashes
        {
            state.can_fast_refresh_committee = true;
            state.skip_committee_write = plan.skip_committee_write;
            state.committee_refresh_raw_key = plan.committee_key.to_array();
            state.committee_refresh_key = plan.committee_key;
            state.encoded_committee = plan.encoded_committee;
            let reward_len = plan.voter_reward_deltas.len();
            state.voter_rewards = plan
                .voter_reward_deltas
                .into_iter()
                .map(|(key, delta)| {
                    let raw = key.to_array();
                    (key, raw, delta, None)
                })
                .collect();
            state.voter_prev_raw = vec![None; reward_len];
        }
        Some(state)
    }

    #[inline]
    pub(super) fn can_reuse_for_range(&self, start_height: u32, max_height: u32) -> bool {
        start_height > 0
            && !GasToken::has_watched_account()
            && self.is_hardfork_enabled_at(Hardfork::HfGorgon, start_height)
                == self.gorgon_enabled_at_init
            && self.is_hardfork_enabled_at(Hardfork::HfGorgon, max_height)
                == self.gorgon_enabled_at_init
            && (!self.is_hardfork_enabled_at(Hardfork::HfHuyao, max_height)
                || (self.temp_storage_checked && self.temp_storage_empty))
    }

    #[inline]
    pub(super) fn is_clean_for_reuse(&self) -> bool {
        self.pending_block_hash_arena.is_empty()
            && self.pending_block_body_arena.is_empty()
            && self.last_current_block.is_none()
            && !self.dirty_total_supply
            && !self.dirty_committee_refresh
            && !self.dirty_voter_rewards
            && self.dirty_committee_balances.iter().all(|&dirty| !dirty)
    }

    /// Invalidates cached GAS account/supply and voter-reward balances after
    /// another block path mutated `GasToken` or `LedgerContract` in the batch.
    /// Caller must call `flush_deferred_writes(..., false)` first so no dirty
    /// writes are lost.
    pub(super) fn invalidate_cached_gas_and_voter_state(&mut self) {
        debug_assert!(self.is_clean_for_reuse());
        self.committee_balances.fill(None);
        self.committee_prev_raw.fill(None);
        self.total_supply = None;
        self.total_supply_prev_raw = None;
        self.committee_refresh_prev_raw = None;
        for (_, _, _, cached) in &mut self.voter_rewards {
            *cached = None;
        }
        self.voter_prev_raw.fill(None);
    }

    #[inline]
    fn has_hardfork_activation_at(&self, block_height: u32) -> bool {
        if block_height == 0 {
            return true;
        }
        if block_height > self.max_activation_height {
            return false;
        }
        self.activation_heights.contains(&block_height)
    }

    #[inline]
    fn is_hardfork_enabled_at(&self, hardfork: Hardfork, index: u32) -> bool {
        super::is_hardfork_enabled_precomputed(
            &self.config_hardfork_heights,
            &self.policy_hardfork_heights,
            self.last_config_managed_height,
            hardfork,
            index,
        )
    }

    #[inline]
    pub(super) fn can_handle_height(&self, height: u32) -> bool {
        height > 0
            && !self.has_hardfork_activation_at(height)
            && (!NeoToken::should_refresh_committee_at(height, self.committee_script_hashes.len())
                || self.can_fast_refresh_committee)
            && (!self.is_hardfork_enabled_at(Hardfork::HfHuyao, height) || self.temp_storage_empty)
    }

    pub(super) fn can_handle_height_range(&self, start_height: u32, end_height: u32) -> bool {
        if start_height == 0 || start_height > end_height {
            return false;
        }
        if self.is_hardfork_enabled_at(Hardfork::HfHuyao, end_height) && !self.temp_storage_empty {
            return false;
        }
        if start_height <= self.max_activation_height
            && self
                .activation_heights
                .iter()
                .any(|&h| h >= start_height && h <= end_height)
        {
            return false;
        }
        if !self.can_fast_refresh_committee {
            let interval = self.committee_script_hashes.len() as u32;
            let rem = start_height % interval;
            let first_refresh = if rem == 0 {
                start_height
            } else {
                start_height.saturating_add(interval - rem)
            };
            if first_refresh <= end_height {
                return false;
            }
        }
        true
    }

    #[inline]
    pub(super) fn can_handle_block(&self, block: &Block) -> bool {
        block.transactions.is_empty()
            && !(block.header.version() == 1
                && !block.header.witness.verification_script().is_empty())
            && self.can_handle_height(block.index())
    }

    /// Conservative pre-flight proof that no block in `[start_height, end_height]`
    /// can make [`Self::prepare_block_state_updates`] decline.
    ///
    /// The receipt-serving batch fast path uses this to decide commit-only raw
    /// ledger staging **before** the first block stages anything: once a
    /// commit-only raw ledger entry has been staged, a later decline can no
    /// longer fall back to the canonical pipeline, so the decision has to be
    /// taken up front.
    ///
    /// Every read uses the same cached-or-snapshot source as
    /// `prepare_block_state_updates`, and every accumulation is bounded by the
    /// worst case over the whole range. All increments are non-negative, so a
    /// non-overflowing worst case implies every prefix sum is representable.
    ///
    /// The proof is self-contained: it also rejects a range that contains a
    /// committee-refresh height while `can_fast_refresh_committee` is `false`,
    /// which is the other way `prepare_block_state_updates` declines. Callers
    /// therefore do not have to pre-filter with
    /// [`Self::can_handle_height_range`].
    pub(super) fn can_prepare_range_without_decline(
        &self,
        snapshot: &PersistenceDataCache,
        start_height: u32,
        end_height: u32,
    ) -> bool {
        if start_height == 0 || start_height > end_height {
            return false;
        }
        let Ok(committee_count) = u32::try_from(self.committee_script_hashes.len()) else {
            return false;
        };
        if committee_count == 0 {
            return false;
        }
        let blocks = u64::from(end_height - start_height) + 1;

        // `prepare_block_state_updates` returns `Ok(None)` at any committee-refresh
        // height when `can_fast_refresh_committee` is `false`, so a refresh height
        // inside the range must fail this proof on its own terms.
        let refresh_blocks = count_multiples_in_range(committee_count, start_height, end_height);
        if refresh_blocks > 0 {
            if !self.can_fast_refresh_committee {
                return false;
            }
            for (key, _, delta, cached) in &self.voter_rewards {
                let Some(current) = (match *cached {
                    Some(v) => Some(v),
                    None => NeoToken::read_non_negative_i128(snapshot, key),
                }) else {
                    return false;
                };
                let Some(total) = delta.checked_mul(i128::from(refresh_blocks)) else {
                    return false;
                };
                if current.checked_add(total).is_none() {
                    return false;
                }
            }
        }

        if self.committee_reward > 0 {
            if GasToken::has_watched_account() {
                return false;
            }
            let Some(supply) = (match self.total_supply {
                Some(v) => Some(v),
                None => self.gas.total_supply_i128_snapshot(snapshot),
            }) else {
                return false;
            };
            let Some(total_minted) = self.committee_reward.checked_mul(i128::from(blocks)) else {
                return false;
            };
            if supply.checked_add(total_minted).is_none() {
                return false;
            }
            for (idx, account) in self.committee_script_hashes.iter().enumerate() {
                let rewards = count_heights_with_remainder(
                    start_height,
                    end_height,
                    committee_count,
                    idx as u32,
                );
                if rewards == 0 {
                    continue;
                }
                let Some(balance) = (match self.committee_balances[idx] {
                    Some(v) => Some(v),
                    None => self.gas.balance_of_i128_snapshot(snapshot, account),
                }) else {
                    return false;
                };
                let Some(total) = self.committee_reward.checked_mul(i128::from(rewards)) else {
                    return false;
                };
                if balance.checked_add(total).is_none() {
                    return false;
                }
            }
        }

        true
    }

    fn prepare_block_state_updates(
        &mut self,
        snapshot: &PersistenceDataCache,
        height: u32,
    ) -> Result<Option<PreparedBlockUpdates>, String> {
        let is_refresh =
            NeoToken::should_refresh_committee_at(height, self.committee_script_hashes.len());
        if is_refresh {
            if !self.can_fast_refresh_committee {
                return Ok(None);
            }
            for (key, _, delta, cached) in &mut self.voter_rewards {
                let Some(current) = (match *cached {
                    Some(v) => Some(v),
                    None => NeoToken::read_non_negative_i128(snapshot, key),
                }) else {
                    return Ok(None);
                };
                if current.checked_add(*delta).is_none() {
                    return Ok(None);
                }
                *cached = Some(current);
            }
        }

        let committee_count = u32::try_from(self.committee_script_hashes.len())
            .map_err(|_| "committee size exceeds u32".to_string())?;
        let reward_index = (height % committee_count) as usize;
        let reward_account = self.committee_script_hashes[reward_index];

        let mut next_balance = None;
        let mut next_supply = None;
        if self.committee_reward > 0 {
            if GasToken::has_watched_account() {
                return Ok(None);
            }
            let Some(balance) = (match self.committee_balances[reward_index] {
                Some(v) => Some(v),
                None => self.gas.balance_of_i128_snapshot(snapshot, &reward_account),
            }) else {
                return Ok(None);
            };
            let Some(new_balance) = balance.checked_add(self.committee_reward) else {
                return Ok(None);
            };
            let Some(supply) = (match self.total_supply {
                Some(v) => Some(v),
                None => self.gas.total_supply_i128_snapshot(snapshot),
            }) else {
                return Ok(None);
            };
            let Some(new_supply) = supply.checked_add(self.committee_reward) else {
                return Ok(None);
            };
            next_balance = Some(new_balance);
            next_supply = Some(new_supply);
        }

        Ok(Some(PreparedBlockUpdates {
            is_refresh,
            reward_index,
            next_balance,
            next_supply,
        }))
    }

    fn preload_cached_balances_and_rewards(&mut self, snapshot: &PersistenceDataCache) {
        if self.committee_reward > 0 {
            if self.total_supply.is_none() {
                self.total_supply = self.gas.total_supply_i128_snapshot(snapshot);
            }
            if self.total_supply_prev_raw.is_none() {
                let key = StorageKey::from_bytes(&GasToken::raw_total_supply_key());
                self.total_supply_prev_raw =
                    Some(snapshot.try_get(&key).map(|i| i.value_bytes().into_owned()));
            }
            for (idx, account) in self.committee_script_hashes.iter().enumerate() {
                if self.committee_balances[idx].is_none() {
                    self.committee_balances[idx] =
                        self.gas.balance_of_i128_snapshot(snapshot, account);
                }
                if self.committee_prev_raw[idx].is_none() {
                    let key = GasToken::account_key(account);
                    self.committee_prev_raw[idx] =
                        Some(snapshot.try_get(&key).map(|i| i.value_bytes().into_owned()));
                }
            }
        }
        if self.can_fast_refresh_committee {
            if !self.skip_committee_write && self.committee_refresh_prev_raw.is_none() {
                self.committee_refresh_prev_raw = Some(
                    snapshot
                        .try_get(&self.committee_refresh_key)
                        .map(|i| i.value_bytes().into_owned()),
                );
            }
            if self.voter_prev_raw.len() < self.voter_rewards.len() {
                self.voter_prev_raw.resize(self.voter_rewards.len(), None);
            }
            for (idx, (key, _, _, cached)) in self.voter_rewards.iter_mut().enumerate() {
                if cached.is_none() {
                    *cached = NeoToken::read_non_negative_i128(snapshot, key);
                }
                if self.voter_prev_raw[idx].is_none() {
                    self.voter_prev_raw[idx] =
                        Some(snapshot.try_get(key).map(|i| i.value_bytes().into_owned()));
                }
            }
        }
    }

    fn has_prev_raw_for(&self, prepared: PreparedBlockUpdates) -> bool {
        if prepared.next_balance.is_some()
            && self
                .committee_prev_raw
                .get(prepared.reward_index)
                .is_none_or(Option::is_none)
        {
            return false;
        }
        if prepared.next_supply.is_some() && self.total_supply_prev_raw.is_none() {
            return false;
        }
        if prepared.is_refresh {
            if !self.skip_committee_write && self.committee_refresh_prev_raw.is_none() {
                return false;
            }
            if self.voter_prev_raw.len() < self.voter_rewards.len()
                || self.voter_prev_raw[..self.voter_rewards.len()]
                    .iter()
                    .any(Option::is_none)
            {
                return false;
            }
        }
        true
    }

    fn prepare_block_state_updates_cached(
        &self,
        height: u32,
    ) -> Result<Option<PreparedBlockUpdates>, String> {
        let is_refresh =
            NeoToken::should_refresh_committee_at(height, self.committee_script_hashes.len());
        if is_refresh {
            if !self.can_fast_refresh_committee {
                return Ok(None);
            }
            for (_, _, delta, cached) in &self.voter_rewards {
                let Some(current) = *cached else {
                    return Ok(None);
                };
                if current.checked_add(*delta).is_none() {
                    return Ok(None);
                }
            }
        }

        let committee_count = u32::try_from(self.committee_script_hashes.len())
            .map_err(|_| "committee size exceeds u32".to_string())?;
        let reward_index = (height % committee_count) as usize;

        let mut next_balance = None;
        let mut next_supply = None;
        if self.committee_reward > 0 {
            if GasToken::has_watched_account() {
                return Ok(None);
            }
            let Some(balance) = self.committee_balances[reward_index] else {
                return Ok(None);
            };
            let Some(new_balance) = balance.checked_add(self.committee_reward) else {
                return Ok(None);
            };
            let Some(supply) = self.total_supply else {
                return Ok(None);
            };
            let Some(new_supply) = supply.checked_add(self.committee_reward) else {
                return Ok(None);
            };
            next_balance = Some(new_balance);
            next_supply = Some(new_supply);
        }

        Ok(Some(PreparedBlockUpdates {
            is_refresh,
            reward_index,
            next_balance,
            next_supply,
        }))
    }

    fn encode_direct_single_block_raw_writes(
        &self,
        prepared: PreparedBlockUpdates,
        block: &Block,
        block_hash: &UInt256,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        let ((raw_hash_key, raw_hash_val), (raw_block_key, raw_block_val)) = self
            .ledger
            .encode_empty_block_raw_entries(&block.header, block_hash)
            .map_err(|error| error.to_string())?;
        let (raw_cur_key, raw_cur_val) = self
            .ledger
            .encode_current_block_raw_entry(block_hash, block.index())
            .map_err(|error| error.to_string())?;

        let extra = if prepared.next_balance.is_some() && prepared.next_supply.is_some() {
            2
        } else {
            0
        } + if prepared.is_refresh {
            usize::from(!self.skip_committee_write) + self.voter_rewards.len()
        } else {
            0
        };
        let mut raw_puts = Vec::with_capacity(3 + extra);
        raw_puts.push((raw_hash_key, raw_hash_val));
        raw_puts.push((raw_block_key, raw_block_val));
        raw_puts.push((raw_cur_key, raw_cur_val));

        if let (Some(new_balance), Some(new_supply)) = (prepared.next_balance, prepared.next_supply)
        {
            let (acct_val, acct_len) = GasToken::encode_account_state_i128_fast(new_balance);
            raw_puts.push((
                self.committee_raw_account_keys[prepared.reward_index].to_vec(),
                acct_val[..acct_len].to_vec(),
            ));
            let (supply_val, supply_len) = GasToken::encode_i128_signed_le(new_supply);
            raw_puts.push((
                GasToken::raw_total_supply_key().to_vec(),
                supply_val[..supply_len].to_vec(),
            ));
        }
        if prepared.is_refresh {
            if !self.skip_committee_write {
                raw_puts.push((
                    self.committee_refresh_raw_key.clone(),
                    self.encoded_committee.clone(),
                ));
            }
            for (_, raw_key, delta, cached) in &self.voter_rewards {
                if let Some(current) = *cached {
                    let (buf, len) = GasToken::encode_i128_signed_le(current + *delta);
                    raw_puts.push((raw_key.clone(), buf[..len].to_vec()));
                }
            }
        }
        Ok(raw_puts)
    }

    fn build_receipts(&self, reward_account: &UInt160) -> Vec<ApplicationExecuted> {
        let on_persist = ApplicationExecuted::new(
            None,
            TriggerType::OnPersist,
            VmState::HALT,
            None,
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let post_notifications = if self.committee_reward > 0 {
            let amount_item = if let Ok(small) = i64::try_from(self.committee_reward) {
                StackItem::from_i64(small)
            } else {
                StackItem::from_int(self.committee_reward)
            };
            vec![NotifyEventArgs::new_with_optional_container(
                None,
                self.gas.hash(),
                "Transfer",
                vec![
                    StackItem::null(),
                    StackItem::from_byte_string(reward_account.as_byte_slice().as_slice()),
                    amount_item,
                ],
            )]
        } else {
            Vec::new()
        };
        let post_persist = ApplicationExecuted::new(
            None,
            TriggerType::PostPersist,
            VmState::HALT,
            None,
            0,
            Vec::new(),
            post_notifications,
            Vec::new(),
        );
        vec![on_persist, post_persist]
    }

    fn commit_prepared_state(&mut self, prepared: PreparedBlockUpdates, mark_dirty: bool) {
        self.commit_prepared_state_inner(prepared, mark_dirty, false);
    }

    fn commit_prepared_state_inner(
        &mut self,
        prepared: PreparedBlockUpdates,
        mark_dirty: bool,
        preserve_prev_raw: bool,
    ) {
        if !preserve_prev_raw {
            if prepared.next_balance.is_some()
                && prepared.reward_index < self.committee_prev_raw.len()
            {
                self.committee_prev_raw[prepared.reward_index] = None;
            }
            if prepared.next_supply.is_some() {
                self.total_supply_prev_raw = None;
            }
            if prepared.is_refresh {
                self.committee_refresh_prev_raw = None;
                self.voter_prev_raw.fill(None);
            }
        }
        if let (Some(new_balance), Some(new_supply)) = (prepared.next_balance, prepared.next_supply)
        {
            self.committee_balances[prepared.reward_index] = Some(new_balance);
            self.total_supply = Some(new_supply);
            if mark_dirty {
                self.dirty_committee_balances[prepared.reward_index] = true;
                self.dirty_total_supply = true;
            }
        }
        if prepared.is_refresh {
            for (_, _, delta, cached) in &mut self.voter_rewards {
                *cached = Some(cached.expect("preloaded voter reward") + *delta);
            }
            if mark_dirty {
                if !self.skip_committee_write {
                    self.dirty_committee_refresh = true;
                }
                if !self.voter_rewards.is_empty() {
                    self.dirty_voter_rewards = true;
                }
            }
        }
    }

    /// Applies the deterministic native contract storage writes for an eligible empty block
    /// and optionally constructs the canonical `OnPersist` / `PostPersist` receipts.
    ///
    /// When `raw_ledger` is `true`, immutable Ledger block/hash/current-block entries stage
    /// as commit-only raw writes instead of entering `dictionary`.
    pub(super) fn apply_block_writes_with_receipts(
        &mut self,
        snapshot: &PersistenceDataCache,
        block: &Block,
        block_hash: &UInt256,
        capture_receipts: bool,
        raw_ledger: bool,
        defer_current_block: bool,
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        let Some(prepared) = self.prepare_block_state_updates(snapshot, block.index())? else {
            return Ok(None);
        };

        // Encode ledger entries before mutating in-memory state so an encode
        // failure leaves the fast cache unchanged.
        let mut raw_ledger_writes: Option<[(Vec<u8>, Vec<u8>); 2]> = None;
        let mut raw_current_block: Option<(Vec<u8>, Vec<u8>)> = None;
        let mut wrapped_ledger_entries: Option<[(StorageKey, StorageItem); 3]> = None;
        if raw_ledger {
            let ((raw_hash_key, raw_hash_val), (raw_block_key, raw_block_val)) = self
                .ledger
                .encode_empty_block_raw_entries(&block.header, block_hash)
                .map_err(|error| error.to_string())?;
            if !defer_current_block {
                raw_current_block = Some(
                    self.ledger
                        .encode_current_block_raw_entry(block_hash, block.index())
                        .map_err(|error| error.to_string())?,
                );
            }
            raw_ledger_writes =
                Some([(raw_hash_key, raw_hash_val), (raw_block_key, raw_block_val)]);
        } else {
            let ((hash_key, hash_item), (block_key, block_item)) = self
                .ledger
                .encode_empty_block_entries(&block.header, block_hash)
                .map_err(|error| error.to_string())?;
            let current_entry = self
                .ledger
                .encode_current_block_entry(block_hash, block.index())
                .map_err(|error| error.to_string())?;
            wrapped_ledger_entries = Some([
                (hash_key, hash_item),
                (block_key, block_item),
                current_entry,
            ]);
        };

        self.commit_prepared_state_inner(prepared, false, true);
        if raw_ledger && defer_current_block {
            self.last_current_block = Some((*block_hash, block.index()));
        }

        let extra_writes = if prepared.next_balance.is_some() && prepared.next_supply.is_some() {
            2
        } else {
            0
        } + if prepared.is_refresh {
            usize::from(!self.skip_committee_write) + self.voter_rewards.len()
        } else {
            0
        };
        let mut writes = Vec::with_capacity(
            wrapped_ledger_entries
                .as_ref()
                .map_or(0, |entries| entries.len())
                + extra_writes,
        );
        let reward_account = self.committee_script_hashes[prepared.reward_index];
        if let (Some(new_balance), Some(new_supply)) = (prepared.next_balance, prepared.next_supply)
        {
            let acct_entry = GasToken::encode_account_entry_i128(&reward_account, new_balance);
            if self.committee_prev_raw[prepared.reward_index].is_some() {
                self.committee_prev_raw[prepared.reward_index] =
                    Some(Some(acct_entry.1.value().to_vec()));
            }
            writes.push(acct_entry);
            let supply_entry = GasToken::encode_total_supply_entry_i128(new_supply);
            if self.total_supply_prev_raw.is_some() {
                self.total_supply_prev_raw = Some(Some(supply_entry.1.value().to_vec()));
            }
            writes.push(supply_entry);
        }
        if prepared.is_refresh {
            if !self.skip_committee_write {
                if self.committee_refresh_prev_raw.is_some() {
                    self.committee_refresh_prev_raw = Some(Some(self.encoded_committee.clone()));
                }
                writes.push((
                    self.committee_refresh_key.clone(),
                    StorageItem::from_bytes(self.encoded_committee.clone()),
                ));
            }
            for (idx, (key, _, _, cached)) in self.voter_rewards.iter().enumerate() {
                if let Some(updated) = *cached {
                    let (buf, len) = GasToken::encode_i128_signed_le(updated);
                    let val_vec = buf[..len].to_vec();
                    if idx < self.voter_prev_raw.len() && self.voter_prev_raw[idx].is_some() {
                        self.voter_prev_raw[idx] = Some(Some(val_vec.clone()));
                    }
                    writes.push((key.clone(), StorageItem::from_bytes(val_vec)));
                }
            }
        }
        if let Some(entries) = wrapped_ledger_entries {
            writes.extend(entries);
        }

        if !writes.is_empty() {
            snapshot
                .try_update_batch_uncached(writes)
                .map_err(|error| error.to_string())?;
        }
        if let Some([hash_entry, block_entry]) = raw_ledger_writes {
            if let Some(current_entry) = raw_current_block {
                snapshot
                    .stage_commit_only_raw_writes_iter(
                        [hash_entry, block_entry, current_entry].into_iter(),
                    )
                    .map_err(|error| error.to_string())?;
            } else {
                snapshot
                    .stage_commit_only_raw_writes_iter([hash_entry, block_entry].into_iter())
                    .map_err(|error| error.to_string())?;
            }
        }

        if !capture_receipts {
            return Ok(Some(Vec::new()));
        }

        Ok(Some(self.build_receipts(&reward_account)))
    }

    fn ensure_prev_raw_loaded(
        &mut self,
        snapshot: &PersistenceDataCache,
        prepared: PreparedBlockUpdates,
    ) {
        if prepared.next_balance.is_some()
            && self.committee_prev_raw[prepared.reward_index].is_none()
        {
            let key = GasToken::account_key(&self.committee_script_hashes[prepared.reward_index]);
            let prev = snapshot
                .try_get(&key)
                .map(|item| item.value_bytes().into_owned());
            self.committee_prev_raw[prepared.reward_index] = Some(prev);
        }
        if prepared.next_supply.is_some() && self.total_supply_prev_raw.is_none() {
            let key = StorageKey::from_bytes(&GasToken::raw_total_supply_key());
            let prev = snapshot
                .try_get(&key)
                .map(|item| item.value_bytes().into_owned());
            self.total_supply_prev_raw = Some(prev);
        }
        if prepared.is_refresh {
            if !self.skip_committee_write && self.committee_refresh_prev_raw.is_none() {
                let prev = snapshot
                    .try_get(&self.committee_refresh_key)
                    .map(|item| item.value_bytes().into_owned());
                self.committee_refresh_prev_raw = Some(prev);
            }
            if self.voter_prev_raw.len() < self.voter_rewards.len() {
                self.voter_prev_raw.resize(self.voter_rewards.len(), None);
            }
            for (idx, (key, _, _, _)) in self.voter_rewards.iter().enumerate() {
                if self.voter_prev_raw[idx].is_none() {
                    let prev = snapshot
                        .try_get(key)
                        .map(|item| item.value_bytes().into_owned());
                    self.voter_prev_raw[idx] = Some(prev);
                }
            }
        }
    }

    /// Accumulates writes across contiguous empty blocks while staging exact
    /// sorted changes (and optional `reverse_changes`) directly for the Stage-B
    /// async MPT pipeline without opening a per-block logical overlay.
    pub(super) fn apply_block_for_async_pipeline(
        &mut self,
        snapshot: &PersistenceDataCache,
        handlers: &crate::state_service::StateServiceCommitHandlers,
        need_reverse: bool,
        block: &Block,
        block_hash: &UInt256,
        expected_remaining: usize,
    ) -> Result<bool, String> {
        let Some(prepared) = self.prepare_block_state_updates(snapshot, block.index())? else {
            return Ok(false);
        };
        let (raw_hash_key, raw_block_key) = self
            .ledger
            .encode_empty_block_raw_into(&block.header, block_hash, &mut self.block_writer)
            .map_err(|error| error.to_string())?;

        if need_reverse {
            self.ensure_prev_raw_loaded(snapshot, prepared);
        }

        let cap = if prepared.next_balance.is_some() && prepared.next_supply.is_some() {
            2
        } else {
            0
        } + if prepared.is_refresh {
            usize::from(!self.skip_committee_write) + self.voter_rewards.len()
        } else {
            0
        };
        let mut entries: Vec<(Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)> = Vec::with_capacity(cap);
        let mut new_acct_bytes: Option<Vec<u8>> = None;
        let mut new_supply_bytes: Option<Vec<u8>> = None;
        if let (Some(new_balance), Some(new_supply)) = (prepared.next_balance, prepared.next_supply)
        {
            let (acct_val, acct_len) = GasToken::encode_account_state_i128_fast(new_balance);
            let acct_vec = acct_val[..acct_len].to_vec();
            let prev_acct = if need_reverse {
                self.committee_prev_raw[prepared.reward_index]
                    .clone()
                    .flatten()
            } else {
                None
            };
            entries.push((
                self.committee_raw_account_keys[prepared.reward_index].to_vec(),
                Some(acct_vec.clone()),
                prev_acct,
            ));
            new_acct_bytes = Some(acct_vec);

            let (supply_val, supply_len) = GasToken::encode_i128_signed_le(new_supply);
            let supply_vec = supply_val[..supply_len].to_vec();
            let prev_supply = if need_reverse {
                self.total_supply_prev_raw.clone().flatten()
            } else {
                None
            };
            entries.push((
                GasToken::raw_total_supply_key().to_vec(),
                Some(supply_vec.clone()),
                prev_supply,
            ));
            new_supply_bytes = Some(supply_vec);
        }
        let mut new_voter_bytes: Vec<Option<Vec<u8>>> = Vec::new();
        if prepared.is_refresh {
            if !self.skip_committee_write {
                let prev_committee = if need_reverse {
                    self.committee_refresh_prev_raw.clone().flatten()
                } else {
                    None
                };
                entries.push((
                    self.committee_refresh_raw_key.clone(),
                    Some(self.encoded_committee.clone()),
                    prev_committee,
                ));
            }
            if need_reverse {
                new_voter_bytes.reserve(self.voter_rewards.len());
            }
            for (idx, (_, raw_key, delta, cached)) in self.voter_rewards.iter().enumerate() {
                let (buf, len) = GasToken::encode_i128_signed_le(
                    cached.expect("preloaded voter reward") + *delta,
                );
                let val_vec = buf[..len].to_vec();
                let prev_voter = if need_reverse {
                    new_voter_bytes.push(Some(val_vec.clone()));
                    self.voter_prev_raw[idx].clone().flatten()
                } else {
                    None
                };
                entries.push((raw_key.clone(), Some(val_vec), prev_voter));
            }
        }
        if entries.len() > 1 {
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        }

        let (changes, reverse_changes) = if need_reverse {
            let mut ch = Vec::with_capacity(entries.len());
            let mut rev = Vec::with_capacity(entries.len());
            for (k, new_v, prev_v) in entries {
                rev.push((k.clone(), prev_v));
                ch.push((k, new_v));
            }
            (ch, Some(rev))
        } else {
            let ch = entries
                .into_iter()
                .map(|(k, new_v, _)| (k, new_v))
                .collect();
            (ch, None)
        };

        handlers
            .stage_direct_async_block(
                block.index(),
                *block_hash,
                snapshot,
                changes,
                reverse_changes,
            )
            .map_err(|error| error.to_string())?;

        if let Some(acct_vec) = new_acct_bytes
            && self.committee_prev_raw[prepared.reward_index].is_some()
        {
            self.committee_prev_raw[prepared.reward_index] = Some(Some(acct_vec));
        }
        if let Some(supply_vec) = new_supply_bytes
            && self.total_supply_prev_raw.is_some()
        {
            self.total_supply_prev_raw = Some(Some(supply_vec));
        }
        if prepared.is_refresh {
            if !self.skip_committee_write && self.committee_refresh_prev_raw.is_some() {
                self.committee_refresh_prev_raw = Some(Some(self.encoded_committee.clone()));
            }
            for (idx, val_opt) in new_voter_bytes.into_iter().enumerate() {
                if let Some(v) = val_opt
                    && self.voter_prev_raw[idx].is_some()
                {
                    self.voter_prev_raw[idx] = Some(Some(v));
                }
            }
        }

        self.commit_prepared_state_inner(prepared, true, true);
        if self.pending_block_hash_arena.is_empty() {
            self.pending_block_hash_arena
                .reserve(expected_remaining, expected_remaining.saturating_mul(41));
            self.pending_block_body_arena
                .reserve(expected_remaining, expected_remaining.saturating_mul(200));
        }
        self.pending_block_hash_arena
            .push(&raw_hash_key, block_hash.as_ref());
        self.pending_block_body_arena
            .push(&raw_block_key, self.block_writer.as_bytes());
        self.last_current_block = Some((*block_hash, block.index()));
        Ok(true)
    }

    /// Accumulates writes across contiguous empty blocks while advancing a batch-scoped
    /// [`crate::state_service::StateRootBatchSession`] directly on stack-encoded contract
    /// storage changes, avoiding per-block logical overlays and HashMap extraction while
    /// producing every exact intermediate `StateRoot(h)` and full-state MPT node.
    pub(super) fn apply_block_for_state_root_session(
        &mut self,
        snapshot: &PersistenceDataCache,
        session: &mut crate::state_service::StateRootBatchSession<'_, '_>,
        block: &Block,
        block_hash: &UInt256,
        expected_remaining: usize,
    ) -> Result<bool, String> {
        let Some(prepared) = self.prepare_block_state_updates(snapshot, block.index())? else {
            return Ok(false);
        };
        let (raw_hash_key, raw_block_key) = self
            .ledger
            .encode_empty_block_raw_into(&block.header, block_hash, &mut self.block_writer)
            .map_err(|error| error.to_string())?;

        let supply_raw_key = GasToken::raw_total_supply_key();
        let advanced = if !prepared.is_refresh {
            if let (Some(new_balance), Some(new_supply)) =
                (prepared.next_balance, prepared.next_supply)
            {
                let (acct_val, acct_len) = GasToken::encode_account_state_i128_fast(new_balance);
                let (supply_val, supply_len) = GasToken::encode_i128_signed_le(new_supply);
                let puts = [
                    (
                        self.committee_raw_account_keys[prepared.reward_index].as_slice(),
                        &acct_val[..acct_len],
                    ),
                    (supply_raw_key.as_slice(), &supply_val[..supply_len]),
                ];
                session
                    .advance_block_puts(block.index(), &puts)
                    .map_err(|error| error.to_string())?
            } else {
                session
                    .advance_block_puts(block.index(), &[])
                    .map_err(|error| error.to_string())?
            }
        } else {
            let mut gas_acct_val = ([0u8; 20], 0usize);
            let mut gas_supply_val = ([0u8; 16], 0usize);
            let has_gas = if let (Some(new_balance), Some(new_supply)) =
                (prepared.next_balance, prepared.next_supply)
            {
                gas_acct_val = GasToken::encode_account_state_i128_fast(new_balance);
                gas_supply_val = GasToken::encode_i128_signed_le(new_supply);
                true
            } else {
                false
            };
            let voter_vals: Vec<([u8; 16], usize)> = self
                .voter_rewards
                .iter()
                .map(|(_, _, delta, cached)| {
                    GasToken::encode_i128_signed_le(
                        cached.expect("preloaded voter reward") + *delta,
                    )
                })
                .collect();
            let mut puts: Vec<(&[u8], &[u8])> = Vec::with_capacity(3 + voter_vals.len());
            if has_gas {
                puts.push((
                    self.committee_raw_account_keys[prepared.reward_index].as_slice(),
                    &gas_acct_val.0[..gas_acct_val.1],
                ));
                puts.push((
                    supply_raw_key.as_slice(),
                    &gas_supply_val.0[..gas_supply_val.1],
                ));
            }
            if !self.skip_committee_write {
                puts.push((
                    self.committee_refresh_raw_key.as_slice(),
                    self.encoded_committee.as_slice(),
                ));
            }
            for ((_, raw_key, _, _), (buf, len)) in self.voter_rewards.iter().zip(voter_vals.iter())
            {
                puts.push((raw_key.as_slice(), &buf[..*len]));
            }
            session
                .advance_block_puts(block.index(), &puts)
                .map_err(|error| error.to_string())?
        };

        if !advanced {
            return Ok(false);
        }

        self.commit_prepared_state(prepared, true);
        if self.pending_block_hash_arena.is_empty() {
            self.pending_block_hash_arena
                .reserve(expected_remaining, expected_remaining.saturating_mul(41));
            self.pending_block_body_arena
                .reserve(expected_remaining, expected_remaining.saturating_mul(200));
        }
        self.pending_block_hash_arena
            .push(&raw_hash_key, block_hash.as_ref());
        self.pending_block_body_arena
            .push(&raw_block_key, self.block_writer.as_bytes());
        self.last_current_block = Some((*block_hash, block.index()));
        Ok(true)
    }

    /// Accumulates writes across contiguous empty blocks in memory (Case A, no commit
    /// participants) so overwritten keys (`GasToken`, `current_block`, committee/voter rows)
    /// are coalesced once and new Ledger block/hash entries bypass `dictionary` on flush.
    pub(super) fn apply_block_deferred(
        &mut self,
        snapshot: &PersistenceDataCache,
        block: &Block,
        block_hash: &UInt256,
        expected_remaining: usize,
    ) -> Result<bool, String> {
        let Some(prepared) = self.prepare_block_state_updates(snapshot, block.index())? else {
            return Ok(false);
        };
        let (raw_hash_key, raw_block_key) = self
            .ledger
            .encode_empty_block_raw_into(&block.header, block_hash, &mut self.block_writer)
            .map_err(|error| error.to_string())?;

        self.commit_prepared_state(prepared, true);

        if self.pending_block_hash_arena.is_empty() {
            self.pending_block_hash_arena
                .reserve(expected_remaining, expected_remaining.saturating_mul(41));
            self.pending_block_body_arena
                .reserve(expected_remaining, expected_remaining.saturating_mul(200));
        }
        self.pending_block_hash_arena
            .push(&raw_hash_key, block_hash.as_ref());
        self.pending_block_body_arena
            .push(&raw_block_key, self.block_writer.as_bytes());
        self.last_current_block = Some((*block_hash, block.index()));
        Ok(true)
    }

    /// Flushes only the deferred `current_block` raw write at the end of a
    /// `raw_ledger` batch so intermediate block pointers are not encoded or staged.
    pub(super) fn flush_deferred_current_block(
        &mut self,
        snapshot: &PersistenceDataCache,
    ) -> Result<(), String> {
        let Some((block_hash, index)) = self.last_current_block.take() else {
            return Ok(());
        };
        let (key, val) = self
            .ledger
            .encode_current_block_raw_entry(&block_hash, index)
            .map_err(|error| error.to_string())?;
        snapshot
            .stage_commit_only_raw_writes_iter(std::iter::once((key, val)))
            .map_err(|error| error.to_string())
    }

    /// Flushes coalesced state writes and accumulated empty-block Ledger entries.
    ///
    /// When `direct_raw_to_store` is `true` (at end-of-batch immediately before
    /// `finish_block_batch()`), immutable Ledger block/hash entries stage through
    /// `stage_commit_only_raw_writes`, bypassing `dictionary` hashing and key sorting.
    /// When `false` (flushing mid-batch before a canonical/tx block), they enter
    /// `dictionary` via `try_update_batch_uncached` so later blocks read them cleanly.
    pub(super) fn flush_deferred_writes(
        &mut self,
        snapshot: &PersistenceDataCache,
        direct_raw_to_store: bool,
    ) -> Result<(), String> {
        if self.pending_block_hash_arena.is_empty()
            && self.pending_block_body_arena.is_empty()
            && self.last_current_block.is_none()
        {
            return Ok(());
        }

        let hash_arena = std::mem::take(&mut self.pending_block_hash_arena);
        let body_arena = std::mem::take(&mut self.pending_block_body_arena);
        let extra_tracked = if direct_raw_to_store {
            0
        } else {
            hash_arena.len() + body_arena.len()
        };
        let mut tracked_writes = Vec::with_capacity(
            2 + self.committee_script_hashes.len() + self.voter_rewards.len() + extra_tracked,
        );
        let last_block_for_memo = self.last_current_block.take();
        if let Some((block_hash, index)) = last_block_for_memo {
            let entry = self
                .ledger
                .encode_current_block_entry(&block_hash, index)
                .map_err(|error| error.to_string())?;
            tracked_writes.push(entry);
        }
        for (idx, dirty) in self.dirty_committee_balances.iter_mut().enumerate() {
            if *dirty {
                *dirty = false;
                if let Some(balance) = self.committee_balances[idx] {
                    tracked_writes.push(GasToken::encode_account_entry_i128(
                        &self.committee_script_hashes[idx],
                        balance,
                    ));
                }
            }
        }
        if self.dirty_total_supply {
            self.dirty_total_supply = false;
            if let Some(supply) = self.total_supply {
                tracked_writes.push(GasToken::encode_total_supply_entry_i128(supply));
            }
        }
        if self.dirty_committee_refresh {
            self.dirty_committee_refresh = false;
            tracked_writes.push((
                self.committee_refresh_key.clone(),
                StorageItem::from_bytes(self.encoded_committee.clone()),
            ));
        }
        if self.dirty_voter_rewards {
            self.dirty_voter_rewards = false;
            for (key, _, _, cached) in &self.voter_rewards {
                if let Some(updated) = *cached {
                    let (buf, len) = GasToken::encode_i128_signed_le(updated);
                    tracked_writes
                        .push((key.clone(), StorageItem::from_bytes(buf[..len].to_vec())));
                }
            }
        }

        let res = if direct_raw_to_store {
            snapshot
                .try_update_batch_uncached(tracked_writes)
                .map_err(|error| error.to_string())?;
            snapshot
                .stage_commit_only_raw_arena(hash_arena)
                .map_err(|error| error.to_string())?;
            snapshot
                .stage_commit_only_raw_arena(body_arena)
                .map_err(|error| error.to_string())
        } else {
            for (raw_key, raw_val) in hash_arena.iter().chain(body_arena.iter()) {
                tracked_writes.push((
                    StorageKey::from_bytes(raw_key),
                    StorageItem::from_bytes(raw_val.to_vec()),
                ));
            }
            snapshot
                .try_update_batch_uncached(tracked_writes)
                .map_err(|error| error.to_string())
        };
        if res.is_ok()
            && let Some((block_hash, index)) = last_block_for_memo
        {
            NeoToken::advance_gas_per_block_memo(
                snapshot.store_token(),
                block_hash,
                index.saturating_add(1),
            );
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NeoSystem;
    use neo_storage::persistence::StoreCache;

    /// Naive inclusive scan used as the oracle for both counting helpers.
    fn naive_count(start: u32, end: u32, modulus: u32, remainder: Option<u32>) -> u64 {
        if start > end {
            return 0;
        }
        let matched = (start..=end)
            .filter(|&height| match remainder {
                Some(remainder) => height % modulus == remainder,
                None => height % modulus == 0,
            })
            .count();
        u64::try_from(matched).expect("scan count fits u64")
    }

    #[test]
    fn count_multiples_in_range_covers_every_boundary() {
        // Exact divisibility on both ends.
        assert_eq!(count_multiples_in_range(3, 3, 9), 3, "3, 6, 9");
        assert_eq!(count_multiples_in_range(3, 4, 8), 1, "6");
        assert_eq!(count_multiples_in_range(3, 1, 2), 0);
        // `start == 0` counts height 0 itself.
        assert_eq!(count_multiples_in_range(3, 0, 10), 4, "0, 3, 6, 9");
        assert_eq!(count_multiples_in_range(1, 0, 0), 1, "only height 0");
        // `start > end` is an empty range.
        assert_eq!(count_multiples_in_range(3, 10, 5), 0);
        assert_eq!(count_multiples_in_range(3, 1, 0), 0);
        // Modulus larger than the whole range.
        assert_eq!(count_multiples_in_range(100, 5, 10), 0);
        assert_eq!(count_multiples_in_range(100, 0, 10), 1, "only height 0");
        // Single-height ranges.
        assert_eq!(count_multiples_in_range(7, 7, 7), 1);
        assert_eq!(count_multiples_in_range(7, 8, 8), 0);
        // `u32::MAX` end with a large modulus stays representable.
        assert_eq!(
            count_multiples_in_range(1, 1, u32::MAX),
            u64::from(u32::MAX)
        );
    }

    #[test]
    fn count_multiples_in_range_matches_naive_scan() {
        for modulus in [1u32, 2, 3, 5, 7, 21] {
            for start in 0..48u32 {
                for end in 0..48u32 {
                    assert_eq!(
                        count_multiples_in_range(modulus, start, end),
                        naive_count(start, end, modulus, None),
                        "modulus={modulus} start={start} end={end}"
                    );
                }
            }
        }
    }

    #[test]
    fn count_heights_with_remainder_covers_every_boundary() {
        assert_eq!(count_heights_with_remainder(1, 9, 3, 0), 3, "3, 6, 9");
        assert_eq!(count_heights_with_remainder(1, 9, 3, 1), 3, "1, 4, 7");
        assert_eq!(count_heights_with_remainder(1, 9, 3, 2), 3, "2, 5, 8");
        // `start == 0` includes height 0 for remainder 0.
        assert_eq!(count_heights_with_remainder(0, 10, 3, 0), 4, "0, 3, 6, 9");
        assert_eq!(count_heights_with_remainder(0, 10, 3, 1), 4, "1, 4, 7, 10");
        // `start > end` is an empty range.
        assert_eq!(count_heights_with_remainder(9, 5, 3, 0), 0);
        // Modulus larger than the whole range.
        assert_eq!(count_heights_with_remainder(5, 5, 100, 5), 1);
        assert_eq!(count_heights_with_remainder(5, 10, 100, 50), 0);
        assert_eq!(count_heights_with_remainder(1, 3, 21, 0), 0);
        // Single-height ranges.
        assert_eq!(count_heights_with_remainder(7, 7, 7, 0), 1);
        assert_eq!(count_heights_with_remainder(7, 7, 7, 3), 0);
    }

    #[test]
    fn count_heights_with_remainder_matches_naive_scan() {
        for modulus in [1u32, 2, 3, 5, 7, 21] {
            for start in 0..48u32 {
                for end in 0..48u32 {
                    for remainder in 0..modulus {
                        assert_eq!(
                            count_heights_with_remainder(start, end, modulus, remainder),
                            naive_count(start, end, modulus, Some(remainder)),
                            "modulus={modulus} start={start} end={end} remainder={remainder}"
                        );
                    }
                }
            }
        }
    }

    /// Writes `balance` into the GAS account row of `committee[index]` out of band.
    fn poison_committee_gas_balance(system: &NeoSystem, settings: &ProtocolSettings, index: usize) {
        let sc = StoreCache::new_from_snapshot(system.store().snapshot());
        let committee = NeoToken::new()
            .committee_script_hashes_snapshot(sc.data_cache(), settings)
            .expect("committee script hashes");
        let victim = committee[index];
        let (buf, len) = GasToken::encode_account_state_i128_fast(i128::MAX - 1);
        let mut sc = StoreCache::new_from_snapshot(system.store().snapshot());
        sc.update(
            StorageKey::from_bytes(&GasToken::raw_account_key(&victim)),
            StorageItem::from_bytes(buf[..len].to_vec()),
        );
        sc.try_commit().expect("external store commit");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn can_prepare_range_without_decline_proves_pristine_range_and_rejects_bad_bounds() {
        let settings = ProtocolSettings::testnet();
        let system = NeoSystem::new(settings.clone(), None, None).expect("system");
        let sc = StoreCache::new_from_snapshot(system.store().snapshot());
        let state =
            EmptyBatchFastState::try_init(sc.data_cache(), Arc::new(settings.clone()), 1, 3)
                .expect("fast state");

        assert!(
            state.can_prepare_range_without_decline(sc.data_cache(), 1, 3),
            "a pristine range with no possible decline must be provable"
        );
        assert!(
            !state.can_prepare_range_without_decline(sc.data_cache(), 0, 3),
            "height 0 is never provable"
        );
        assert!(
            !state.can_prepare_range_without_decline(sc.data_cache(), 4, 3),
            "an inverted range is never provable"
        );

        system.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn can_prepare_range_without_decline_rejects_i128_balance_overflow() {
        let settings = ProtocolSettings::testnet();
        let committee = settings.committee_members_count();
        assert!(
            committee >= 4,
            "need at least 4 committee members so height 2 rewards its own member"
        );
        let system = NeoSystem::new(settings.clone(), None, None).expect("system");

        // `reward_index = height % committee_count`, so height 2 rewards `committee[2]`.
        poison_committee_gas_balance(&system, &settings, 2);

        let sc = StoreCache::new_from_snapshot(system.store().snapshot());
        let state =
            EmptyBatchFastState::try_init(sc.data_cache(), Arc::new(settings.clone()), 1, 3)
                .expect("fast state after poison");
        assert!(
            !state.can_prepare_range_without_decline(sc.data_cache(), 1, 3),
            "an i128 committee-balance overflow inside the range must fail the pre-flight"
        );
        assert!(
            state.can_prepare_range_without_decline(sc.data_cache(), 3, 3),
            "a range that skips the poisoned member must stay provable"
        );

        system.shutdown().await.expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn can_prepare_range_without_decline_is_self_contained_for_committee_refresh() {
        let settings = ProtocolSettings::testnet();
        let committee =
            u32::try_from(settings.committee_members_count()).expect("committee size fits u32");
        assert!(
            committee >= 4,
            "need a committee size that keeps heights 1..=3 refresh-free"
        );
        let system = NeoSystem::new(settings.clone(), None, None).expect("system");
        let sc = StoreCache::new_from_snapshot(system.store().snapshot());
        let mut state = EmptyBatchFastState::try_init(
            sc.data_cache(),
            Arc::new(settings.clone()),
            1,
            committee,
        )
        .expect("fast state");

        // Height `committee` is a committee-refresh height inside `[1, committee]`.
        state.can_fast_refresh_committee = false;
        assert!(
            !state.can_prepare_range_without_decline(sc.data_cache(), 1, committee),
            "a refresh height without `can_fast_refresh_committee` must fail the pre-flight on its own"
        );

        // Stopping one height earlier leaves no refresh height in the range.
        assert!(
            state.can_prepare_range_without_decline(sc.data_cache(), 1, committee - 1),
            "a range without a committee-refresh height must stay provable"
        );

        // With `can_fast_refresh_committee` the same range is provable again.
        state.can_fast_refresh_committee = true;
        assert!(
            state.can_prepare_range_without_decline(sc.data_cache(), 1, committee),
            "a refresh height with `can_fast_refresh_committee` must not be rejected"
        );

        system.shutdown().await.expect("shutdown");
    }
}
