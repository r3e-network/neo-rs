//! Direct deterministic native execution fast path for empty blocks inside
//! `NeoSystem::persist_block_batch`.
//!
//! Covers transaction-free blocks at `height > 0` that do not trigger a
//! committee refresh, hardfork activation, receipt capture, profiling, or
//! pending temporary-storage expiration sweep.

use neo_native_contracts::{
    ContractManagement, GasToken, LedgerContract, NativeContract as _, NeoToken, PolicyContract,
    TemporaryStorage,
};
use neo_primitives::{TriggerType, UInt160, UInt256};
use neo_protocol::execution::{ApplicationExecuted, Block};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::persistence::PersistenceDataCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{NotifyEventArgs, StackItem, VmState};
use std::sync::Arc;

pub(super) struct EmptyBatchFastState {
    settings: Arc<ProtocolSettings>,
    policy_hardfork_heights: [Option<u32>; Hardfork::COUNT],
    committee_script_hashes: Vec<UInt160>,
    committee_balances: Vec<Option<i128>>,
    dirty_committee_balances: Vec<bool>,
    total_supply: Option<i128>,
    dirty_total_supply: bool,
    committee_reward: i128,
    temp_storage_empty: bool,
    can_fast_refresh_committee: bool,
    committee_refresh_key: StorageKey,
    encoded_committee: Vec<u8>,
    skip_committee_write: bool,
    dirty_committee_refresh: bool,
    voter_rewards: Vec<(StorageKey, i128, Option<i128>)>,
    dirty_voter_rewards: bool,
    last_current_block: Option<(UInt256, u32)>,
    pending_raw_ledger_writes: Vec<(Vec<u8>, Vec<u8>)>,
    ledger: LedgerContract,
    gas: GasToken,
}

/// Cross-block fast-path cache for contiguous single empty blocks persisted via
/// `NeoSystem::persist_block`.
///
/// Keyed by `(expected_height, expected_prev_hash)` and invalidated whenever
/// any canonical or batch persistence path runs, or whenever a block does not
/// match the expected contiguous tip or crosses a hardfork activation height.
pub(crate) struct SingleEmptyFastCache {
    expected_height: u32,
    expected_prev_hash: UInt256,
    state: EmptyBatchFastState,
}

impl SingleEmptyFastCache {
    pub(super) fn matches(&self, block: &Block) -> bool {
        self.expected_height == block.index()
            && self.expected_prev_hash == block.header.previous_hash
            && self.state.can_handle_block(block)
    }

    pub(super) fn try_init_for_block(
        snapshot: &PersistenceDataCache,
        settings: Arc<ProtocolSettings>,
        block: &Block,
    ) -> Option<Self> {
        let height = block.index();
        let state = EmptyBatchFastState::try_init(snapshot, settings, height, height)?;
        if !state.can_handle_block(block) {
            return None;
        }
        Some(Self {
            expected_height: height,
            expected_prev_hash: block.header.previous_hash,
            state,
        })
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

        let mut policy_hardfork_heights = [None; Hardfork::COUNT];
        for (hardfork, height) in PolicyContract::all_hardfork_heights(snapshot) {
            policy_hardfork_heights[usize::from(hardfork.index())] = Some(height);
        }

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

        let member_count = committee_script_hashes.len();
        let mut state = Self {
            settings,
            policy_hardfork_heights,
            committee_balances: vec![None; member_count],
            dirty_committee_balances: vec![false; member_count],
            committee_script_hashes,
            total_supply: None,
            dirty_total_supply: false,
            committee_reward,
            temp_storage_empty: true,
            can_fast_refresh_committee: false,
            committee_refresh_key: StorageKey::new(0, Vec::new()),
            encoded_committee: Vec::new(),
            skip_committee_write: false,
            dirty_committee_refresh: false,
            voter_rewards: Vec::new(),
            dirty_voter_rewards: false,
            last_current_block: None,
            pending_raw_ledger_writes: Vec::new(),
            ledger: LedgerContract::new(),
            gas: GasToken::new(),
        };
        if state.is_hardfork_enabled_at(Hardfork::HfHuyao, max_height) {
            state.temp_storage_empty = !TemporaryStorage::has_any_valid_till_entries(snapshot);
        }

        let gorgon_start = state.is_hardfork_enabled_at(Hardfork::HfGorgon, start_height);
        let gorgon_end = state.is_hardfork_enabled_at(Hardfork::HfGorgon, max_height);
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
            state.committee_refresh_key = plan.committee_key;
            state.encoded_committee = plan.encoded_committee;
            state.voter_rewards = plan
                .voter_reward_deltas
                .into_iter()
                .map(|(key, delta)| (key, delta, None))
                .collect();
        }
        Some(state)
    }

    #[inline]
    fn hardfork_activation_height_at(&self, hardfork: Hardfork, index: u32) -> Option<u32> {
        let from_policy = !hardfork.is_config_managed()
            || (index > 0
                && self
                    .settings
                    .is_hardfork_enabled(Hardfork::LAST_CONFIG_MANAGED, index - 1));
        if !from_policy {
            return self.settings.hardforks.get(&hardfork).copied();
        }
        self.policy_hardfork_heights[usize::from(hardfork.index())]
    }

    #[inline]
    fn has_hardfork_activation_at(&self, block_height: u32) -> bool {
        if block_height == 0 {
            return true;
        }
        Hardfork::ALL
            .into_iter()
            .any(|hf| self.hardfork_activation_height_at(hf, block_height) == Some(block_height))
    }

    #[inline]
    fn is_hardfork_enabled_at(&self, hardfork: Hardfork, index: u32) -> bool {
        self.hardfork_activation_height_at(hardfork, index)
            .is_some_and(|height| index >= height)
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
        start_height <= end_height
            && (start_height..=end_height).all(|height| self.can_handle_height(height))
    }

    #[inline]
    pub(super) fn can_handle_block(&self, block: &Block) -> bool {
        block.transactions.is_empty()
            && block.header.witnesses.len() == 1
            && self.can_handle_height(block.index())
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
            for (key, delta, cached) in &mut self.voter_rewards {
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

    fn commit_prepared_state(&mut self, prepared: PreparedBlockUpdates, mark_dirty: bool) {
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
            for (_, delta, cached) in &mut self.voter_rewards {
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

        self.commit_prepared_state(prepared, false);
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
            writes.push(GasToken::encode_account_entry_i128(
                &reward_account,
                new_balance,
            ));
            writes.push(GasToken::encode_total_supply_entry_i128(new_supply));
        }
        if prepared.is_refresh {
            if !self.skip_committee_write {
                writes.push((
                    self.committee_refresh_key.clone(),
                    StorageItem::from_bytes(self.encoded_committee.clone()),
                ));
            }
            for (key, _, cached) in &self.voter_rewards {
                if let Some(updated) = *cached {
                    let (buf, len) = GasToken::encode_i128_signed_le(updated);
                    writes.push((key.clone(), StorageItem::from_bytes(buf[..len].to_vec())));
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
                "Transfer".to_string(),
                vec![
                    StackItem::null(),
                    StackItem::from_byte_string(reward_account.to_bytes()),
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
        Ok(Some(vec![on_persist, post_persist]))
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
        let ((raw_hash_key, raw_hash_val), (raw_block_key, raw_block_val)) = self
            .ledger
            .encode_empty_block_raw_entries(&block.header, block_hash)
            .map_err(|error| error.to_string())?;

        self.commit_prepared_state(prepared, true);

        if self.pending_raw_ledger_writes.capacity() == 0 {
            self.pending_raw_ledger_writes
                .reserve(expected_remaining.saturating_mul(2));
        }
        self.pending_raw_ledger_writes
            .push((raw_hash_key, raw_hash_val));
        self.pending_raw_ledger_writes
            .push((raw_block_key, raw_block_val));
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
        if self.pending_raw_ledger_writes.is_empty() && self.last_current_block.is_none() {
            return Ok(());
        }

        let raw_ledger = std::mem::take(&mut self.pending_raw_ledger_writes);
        let extra_tracked = if direct_raw_to_store {
            0
        } else {
            raw_ledger.len()
        };
        let mut tracked_writes = Vec::with_capacity(
            2 + self.committee_script_hashes.len() + self.voter_rewards.len() + extra_tracked,
        );
        if let Some((block_hash, index)) = self.last_current_block.take() {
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
            for (key, _, cached) in &self.voter_rewards {
                if let Some(updated) = *cached {
                    let (buf, len) = GasToken::encode_i128_signed_le(updated);
                    tracked_writes
                        .push((key.clone(), StorageItem::from_bytes(buf[..len].to_vec())));
                }
            }
        }

        if direct_raw_to_store {
            snapshot
                .try_update_batch_uncached(tracked_writes)
                .map_err(|error| error.to_string())?;
            snapshot
                .stage_commit_only_raw_writes(raw_ledger)
                .map_err(|error| error.to_string())
        } else {
            for (raw_key, raw_val) in raw_ledger {
                tracked_writes.push((
                    StorageKey::from_bytes(&raw_key),
                    StorageItem::from_bytes(raw_val),
                ));
            }
            snapshot
                .try_update_batch_uncached(tracked_writes)
                .map_err(|error| error.to_string())
        }
    }
}
