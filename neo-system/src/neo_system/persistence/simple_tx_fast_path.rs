use super::fast_path_kernel::{
    HardforkTables, compute_plain_gas_transfer_balances, is_gas_transfer_witness_authorized,
    make_gas_transfer_notification,
};
use super::{ExecutionStats, is_hardfork_enabled_precomputed};
use hashbrown::{HashMap, HashSet};
use neo_execution::application_engine::execution_strategy::{
    ExecutionStrategyObserver, RelaxedTransferParams, TrivialRetParams,
    parse_relaxed_fast_path_candidate, parse_trivial_ret_script,
};
use neo_execution::application_engine::{
    EngineNativeServices, FEMTO_PER_DATOSHI, NATIVE_METHOD_ENTRY_INSTRUCTIONS,
    NativeContractsCache, compute_relaxed_nep17_transfer_femto, compute_trivial_ret_femto,
    femto_to_datoshi_ceil,
};
use neo_execution::contract::Contract;
use neo_execution::ledger::ApplicationExecuted;
use neo_execution::{
    ContractManagement, GasToken, LedgerContract, NativeContract, NeoToken, PolicyContract,
    TemporaryStorage,
};
use neo_primitives::{CallFlags, TriggerType, UInt160, UInt256, Verifiable};
use neo_protocol::payloads::Block;
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_storage::persistence::{PersistenceDataCache, ReadOnlyStoreGeneric, Store};
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{ExecutionEngineLimits, OpCode, VmState};
use parking_lot::Mutex;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
struct AccountEntry {
    balance: i128,
    existed_in_store: bool,
    dirty: bool,
}

enum FastBlockStateRootTarget<'a, 'b, 'c> {
    None,
    SyncSession(&'a mut crate::state_service::StateRootBatchSession<'b, 'c>),
    Async {
        handlers: &'a crate::state_service::StateServiceCommitHandlers,
        need_reverse: bool,
        block_hash: UInt256,
    },
}

enum PrevRawSlot {
    Account(UInt160),
    TotalSupply,
    Committee,
    Voter(StorageKey),
}

#[derive(Clone)]
enum ParsedTxAction {
    TrivialRet {
        required_femto: i128,
    },
    SimpleGasTransfer {
        from: UInt160,
        to: UInt160,
        amount: i128,
        required_femto: i128,
        has_assert: bool,
    },
}

/// Persistent single-block fast-path cache for non-empty blocks whose
/// transactions only invoke plain `GasToken.transfer` calls and/or trivial
/// `RET`/`NOP` scripts without needing an `ApplicationEngine`.
pub(crate) struct SingleSimpleTxFastCache {
    state: SimpleTxFastState,
    last_height: u32,
    last_hash: UInt256,
    store_generation: u64,
}

impl SingleSimpleTxFastCache {
    pub(crate) fn try_init_for_block(
        snapshot: &PersistenceDataCache,
        settings: &Arc<ProtocolSettings>,
        native_services: &EngineNativeServices,
        native_method_cache: &Arc<Mutex<NativeContractsCache>>,
        block: &Block,
    ) -> Result<Option<Self>, String> {
        let Some(state) = SimpleTxFastState::try_init(
            snapshot,
            settings,
            native_services,
            native_method_cache,
            block.index(),
        )?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            state,
            last_height: block.index(),
            last_hash: *block.header.prev_hash(),
            store_generation: 0,
        }))
    }

    #[inline]
    pub(super) fn set_store_generation(&mut self, store_generation: u64) {
        self.store_generation = store_generation;
    }

    #[inline]
    pub(crate) fn matches(&self, block: &Block, store_generation: u64) -> bool {
        self.store_generation != 0
            && self.store_generation == store_generation
            && block.index() == self.last_height.saturating_add(1)
            && *block.header.prev_hash() == self.last_hash
    }

    #[inline]
    pub(super) fn into_state(self) -> SimpleTxFastState {
        self.state
    }

    #[inline]
    pub(super) fn from_state(
        state: SimpleTxFastState,
        last_height: u32,
        last_hash: UInt256,
        store_generation: u64,
    ) -> Self {
        Self {
            state,
            last_height,
            last_hash,
            store_generation,
        }
    }

    pub(crate) fn apply_block_writes_with_receipts(
        &mut self,
        snapshot: &PersistenceDataCache,
        native_services: &EngineNativeServices,
        block: &Block,
        block_hash: &UInt256,
        capture_receipts: bool,
        raw_ledger: bool,
        execution_stats: &ExecutionStats,
        state_reads: Option<&neo_storage::BlockStateReadsCollector>,
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        let receipts = self.state.apply_block_writes_with_receipts(
            snapshot,
            native_services,
            block,
            block_hash,
            capture_receipts,
            raw_ledger,
            execution_stats,
            state_reads,
        )?;
        if receipts.is_some() {
            self.last_height = block.index();
            self.last_hash = *block_hash;
        }
        Ok(receipts)
    }

    #[inline]
    pub(crate) fn last_block_parallel_conflicts(&self) -> u64 {
        self.state.last_block_parallel_conflicts()
    }

    /// Directly commits an eligible contiguous simple-tx block together with its
    /// pruned `PathTrie` (`full_state = false`) state-root update in a single
    /// atomic `commit_owned_entry_changes` call — bypassing `StoreSnapshot`,
    /// `StoreTransaction`, and `PersistenceDataCache` entirely.
    ///
    /// Returns `Ok(None)` without mutating cached state whenever any account,
    /// `plain_accounts` entry, or `prev_raw` slot is cold, or on committee
    /// refresh heights, so the standard snapshot path loads and warms it cleanly.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_apply_direct_with_state_service(
        &mut self,
        store: &dyn Store,
        handlers: &crate::state_service::StateServiceCommitHandlers,
        state_store: Option<Arc<dyn crate::state_service::StateStoreService>>,
        block: &Block,
        block_hash: &UInt256,
        capture_receipts: bool,
        execution_stats: &ExecutionStats,
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        if !store.supports_direct_commit()
            || !store.supports_raw_arena_commit()
            || !self.matches(block, store.state_generation())
        {
            return Ok(None);
        }
        let Some(receipts) = self.state.try_apply_direct_with_state_service(
            store,
            handlers,
            state_store,
            block,
            block_hash,
            capture_receipts,
            execution_stats,
        )?
        else {
            return Ok(None);
        };
        self.last_height = block.index();
        self.last_hash = *block_hash;
        self.store_generation = store.state_generation();
        Ok(Some(receipts))
    }
}

/// Coalesced zero-`ApplicationEngine` fast path for contiguous blocks whose
/// transactions are exclusively plain `GasToken.transfer` calls or trivial
/// `[]`/`RET`/`NOP* [RET]` scripts.
///
/// Safety invariant: every block is fully validated and simulated against a
/// scratch account overlay before mutating either cached state or `snapshot`.
/// Any unsupported pattern, insufficient balance, overflow, hardfork activation,
/// contract participant, or non-trivial committee change declines cleanly before
/// mutating any durable state so canonical execution handles the block.
pub(super) struct SimpleTxFastState {
    settings: Arc<ProtocolSettings>,
    config_hardfork_heights: [Option<u32>; Hardfork::COUNT],
    policy_hardfork_heights: [Option<u32>; Hardfork::COUNT],
    last_config_managed_height: Option<u32>,
    activation_heights: Vec<u32>,
    max_activation_height: u32,
    gas_hash: UInt160,
    ledger: LedgerContract,
    neo: NeoToken,
    committee_count: usize,
    committee_script_hashes: Vec<UInt160>,
    validators_script_hashes: Vec<UInt160>,
    committee_reward: i128,
    exec_fee_factor: i64,
    storage_price: u32,
    faun_enabled: bool,
    huyao_enabled: bool,
    temp_storage_empty: bool,
    gas_transfer_cpu_fee: i64,
    gas_transfer_storage_fee: i64,
    ret_only_femto: i128,
    max_instructions: u64,
    accounts: HashMap<UInt160, AccountEntry>,
    account_prev_raw: HashMap<UInt160, Option<Vec<u8>>>,
    dirty_account_addrs: Vec<UInt160>,
    total_supply: i128,
    total_supply_prev_raw: Option<Option<Vec<u8>>>,
    dirty_total_supply: bool,
    plain_accounts: HashMap<UInt160, bool>,
    voter_rewards: HashMap<StorageKey, i128>,
    voter_prev_raw: HashMap<StorageKey, Option<Vec<u8>>>,
    dirty_voter_rewards: HashSet<StorageKey>,
    committee_prev_raw: Option<Option<Vec<u8>>>,
    dirty_committee_refresh: Option<(StorageKey, Vec<u8>)>,
    pending_raw_ledger_writes: neo_storage::persistence::data_cache::RawWriteArena,
    seen_tx_hashes: HashSet<UInt256>,
    last_current_block: Option<(UInt256, u32)>,
    scratch_accounts: Vec<(UInt160, AccountEntry)>,
    scratch_account_index: HashMap<UInt160, usize>,
    scratch_actions: Vec<(UInt256, UInt160, i128, ParsedTxAction)>,
    scratch_tx_hashes: Vec<UInt256>,
    scratch_tx_hash_set: HashSet<UInt256>,
    scratch_voter_deltas: Vec<(StorageKey, i128)>,
    scratch_written_accounts: Vec<bool>,
    scratch_direct_puts: neo_storage::persistence::data_cache::RawWriteArena,
    scratch_direct_deletes: Vec<Vec<u8>>,
    last_block_parallel_conflicts: u64,
}

impl SimpleTxFastState {
    /// Zero-alloc bytecode pre-filter checked before [`Self::try_init`] so
    /// non-candidate smart-contract blocks never pay snapshot initialization.
    #[inline]
    pub(super) fn is_block_script_candidate(block: &Block) -> bool {
        if block.transactions.is_empty() {
            return false;
        }
        let gas_hash = GasToken::contract_hash();
        block.transactions.iter().all(|tx| {
            tx.attributes().is_empty()
                && tx.signers().len() == 1
                && tx.witnesses().len() == 1
                && (parse_trivial_ret_script(tx.script()).is_some()
                    || parse_relaxed_fast_path_candidate(tx.script())
                        .is_some_and(|p| p.contract_hash_bytes() == gas_hash.as_byte_slice()))
        })
    }

    pub(super) fn try_init(
        snapshot: &PersistenceDataCache,
        settings: &Arc<ProtocolSettings>,
        _native_services: &EngineNativeServices,
        native_method_cache: &Arc<Mutex<NativeContractsCache>>,
        start_height: u32,
    ) -> Result<Option<Self>, String> {
        if start_height == 0 || GasToken::has_watched_account() {
            return Ok(None);
        }

        let tables = HardforkTables::load(settings, snapshot);
        let config_hardfork_heights = tables.config;
        let policy_hardfork_heights = tables.policy;
        let last_config_managed_height = tables.last_config_managed;
        let activation_heights = tables.collect_activation_heights();
        let max_activation_height = activation_heights.last().copied().unwrap_or(0);
        if start_height <= max_activation_height
            && activation_heights.binary_search(&start_height).is_ok()
        {
            return Ok(None);
        }

        let gas = GasToken::new();
        let neo = NeoToken::new();
        let policy = PolicyContract::new();
        let ledger = LedgerContract::new();
        let gas_hash = gas.hash();

        let is_active = |hf, h| {
            is_hardfork_enabled_precomputed(
                &config_hardfork_heights,
                &policy_hardfork_heights,
                last_config_managed_height,
                hf,
                h,
            )
        };
        if !gas.is_active_with(&is_active, start_height) {
            return Ok(None);
        }
        if policy
            .is_blocked_snapshot(snapshot, &gas_hash)
            .map_err(|error| error.to_string())?
        {
            return Ok(None);
        }

        let faun_enabled = is_hardfork_enabled_precomputed(
            &config_hardfork_heights,
            &policy_hardfork_heights,
            last_config_managed_height,
            Hardfork::HfFaun,
            start_height,
        );
        let huyao_enabled = is_hardfork_enabled_precomputed(
            &config_hardfork_heights,
            &policy_hardfork_heights,
            last_config_managed_height,
            Hardfork::HfHuyao,
            start_height,
        );
        // C# `ApplicationEngine` constructor checks `ProtocolSettings::is_hardfork_enabled`
        // for Faun exec-fee scaling and Huyao dynamic pricing; decline to canonical execution
        // if config and Policy views ever disagree at `start_height`.
        if faun_enabled != settings.is_hardfork_enabled(Hardfork::HfFaun, start_height)
            || huyao_enabled != settings.is_hardfork_enabled(Hardfork::HfHuyao, start_height)
        {
            return Ok(None);
        }
        // C# v3.11.3 `TemporaryStorage.PostPersistAsync` deletes expired records on every
        // Huyao+ block. Decline the fast path whenever any TemporaryStorage expiry entry
        // exists so canonical PostPersist runs the exact expiry sweep.
        let temp_storage_empty = if huyao_enabled {
            !TemporaryStorage::has_any_valid_till_entries(snapshot)
        } else {
            true
        };
        if huyao_enabled && !temp_storage_empty {
            return Ok(None);
        }
        if faun_enabled && policy.is_contract_whitelisted_any_snapshot(snapshot, &gas_hash) {
            return Ok(None);
        }

        let Some((exec_fee_factor, storage_price)) =
            policy.get_fee_settings_snapshot(snapshot, faun_enabled)
        else {
            return Ok(None);
        };

        let method_meta = {
            let mut cache = native_method_cache.lock();
            cache
                .get_or_build(&gas)
                .get_method_shared_with("transfer", 4, is_active, start_height)
                .ok()
                .flatten()
        };
        let Some(method_meta) = method_meta else {
            return Ok(None);
        };
        let Some(required_flags) = CallFlags::from_bits(method_meta.required_call_flags) else {
            return Ok(None);
        };
        if !CallFlags::ALL.contains(required_flags)
            || method_meta.cpu_fee < 0
            || method_meta.storage_fee < 0
        {
            return Ok(None);
        }

        if neo.has_gas_per_block_record_after(snapshot, start_height) {
            return Ok(None);
        }
        let gas_per_block =
            neo.get_gas_per_block_snapshot(snapshot, start_height.saturating_add(1));
        let Some(committee_reward) = NeoToken::committee_reward_i128(&gas_per_block) else {
            return Ok(None);
        };
        if committee_reward < 0 {
            return Ok(None);
        }

        let committee_count = settings.committee_members_count();
        if committee_count == 0 {
            return Ok(None);
        }
        let validators_count = usize::try_from(settings.validators_count.max(0)).unwrap_or(0);
        let committee_script_hashes = neo
            .committee_script_hashes_snapshot(snapshot, settings)
            .map_err(|error| error.to_string())?;
        if committee_script_hashes.len() != committee_count {
            return Ok(None);
        }
        let Ok(validators) =
            neo.get_next_block_validators_snapshot(snapshot, validators_count, settings)
        else {
            return Ok(None);
        };
        let validators_script_hashes = validators
            .into_iter()
            .map(|pk| Contract::create_signature_contract(pk).script_hash())
            .collect();

        let supply_key = StorageKey::from_bytes(&GasToken::raw_total_supply_key());
        let (total_supply, total_supply_prev_raw) = match snapshot.try_get(&supply_key) {
            Some(item) => {
                let bytes = item.value_bytes();
                let decoded = if bytes.is_empty() {
                    Some(0)
                } else {
                    GasToken::decode_i128_signed_le(bytes.as_ref()).or_else(|| {
                        i128::try_from(neo_execution::StorageItemExt::to_bigint(&item)).ok()
                    })
                };
                let Some(supply) = decoded.filter(|&v| v >= 0) else {
                    return Ok(None);
                };
                (supply, Some(Some(bytes.into_owned())))
            }
            None => (0, Some(None)),
        };

        let ret_only_femto = compute_trivial_ret_femto(
            TrivialRetParams {
                nop_count: 0,
                has_ret: true,
            },
            exec_fee_factor,
            huyao_enabled,
        );

        Ok(Some(Self {
            settings: Arc::clone(settings),
            config_hardfork_heights,
            policy_hardfork_heights,
            last_config_managed_height,
            activation_heights,
            max_activation_height,
            gas_hash,
            ledger,
            neo,
            committee_count,
            committee_script_hashes,
            validators_script_hashes,
            committee_reward,
            exec_fee_factor,
            storage_price,
            faun_enabled,
            huyao_enabled,
            temp_storage_empty,
            gas_transfer_cpu_fee: method_meta.cpu_fee,
            gas_transfer_storage_fee: method_meta.storage_fee,
            ret_only_femto,
            max_instructions: ExecutionEngineLimits::default().max_instructions,
            accounts: HashMap::with_capacity(64),
            account_prev_raw: HashMap::with_capacity(64),
            dirty_account_addrs: Vec::with_capacity(64),
            total_supply,
            total_supply_prev_raw,
            dirty_total_supply: false,
            plain_accounts: HashMap::with_capacity(64),
            voter_rewards: HashMap::with_capacity(committee_count),
            voter_prev_raw: HashMap::with_capacity(committee_count),
            dirty_voter_rewards: HashSet::with_capacity(committee_count),
            committee_prev_raw: None,
            dirty_committee_refresh: None,
            pending_raw_ledger_writes: neo_storage::persistence::data_cache::RawWriteArena::new(),
            seen_tx_hashes: HashSet::with_capacity(256),
            last_current_block: None,
            scratch_accounts: Vec::with_capacity(32),
            scratch_account_index: HashMap::with_capacity(64),
            scratch_actions: Vec::with_capacity(32),
            scratch_tx_hashes: Vec::with_capacity(32),
            scratch_tx_hash_set: HashSet::with_capacity(32),
            scratch_voter_deltas: Vec::with_capacity(committee_count),
            scratch_written_accounts: Vec::with_capacity(64),
            scratch_direct_puts: neo_storage::persistence::data_cache::RawWriteArena::new(),
            scratch_direct_deletes: Vec::new(),
            last_block_parallel_conflicts: 0,
        }))
    }

    #[inline]
    pub(super) fn last_block_parallel_conflicts(&self) -> u64 {
        self.last_block_parallel_conflicts
    }

    #[inline]
    pub(super) fn has_deferred_writes(&self) -> bool {
        !self.pending_raw_ledger_writes.is_empty()
            || self.last_current_block.is_some()
            || !self.dirty_account_addrs.is_empty()
            || self.dirty_total_supply
            || self.dirty_committee_refresh.is_some()
            || !self.dirty_voter_rewards.is_empty()
    }

    #[inline]
    pub(super) fn can_reuse_at_height(&self, height: u32) -> bool {
        height > 0
            && !GasToken::has_watched_account()
            && is_hardfork_enabled_precomputed(
                &self.config_hardfork_heights,
                &self.policy_hardfork_heights,
                self.last_config_managed_height,
                Hardfork::HfFaun,
                height,
            ) == self.faun_enabled
            && is_hardfork_enabled_precomputed(
                &self.config_hardfork_heights,
                &self.policy_hardfork_heights,
                self.last_config_managed_height,
                Hardfork::HfHuyao,
                height,
            ) == self.huyao_enabled
            && (!self.huyao_enabled || self.temp_storage_empty)
    }

    /// Invalidates cached GAS balances and voter rewards after another block
    /// path mutated `GasToken` or `LedgerContract` in the same batch, reloading
    /// `total_supply` from `snapshot`. Caller must flush deferred writes first.
    pub(super) fn invalidate_cached_gas_and_voter_state(
        &mut self,
        snapshot: &PersistenceDataCache,
    ) -> bool {
        debug_assert!(!self.has_deferred_writes());
        self.accounts.clear();
        self.account_prev_raw.clear();
        self.dirty_account_addrs.clear();
        self.voter_rewards.clear();
        self.voter_prev_raw.clear();
        self.dirty_voter_rewards.clear();
        self.committee_prev_raw = None;
        self.dirty_committee_refresh = None;
        self.total_supply_prev_raw = None;
        self.dirty_total_supply = false;
        self.seen_tx_hashes.clear();
        let supply_key = StorageKey::from_bytes(&GasToken::raw_total_supply_key());
        let (supply, prev_raw) = match snapshot.try_get(&supply_key) {
            Some(item) => {
                let bytes = item.value_bytes();
                let decoded = if bytes.is_empty() {
                    Some(0)
                } else {
                    GasToken::decode_i128_signed_le(bytes.as_ref()).or_else(|| {
                        i128::try_from(neo_execution::StorageItemExt::to_bigint(&item)).ok()
                    })
                };
                let Some(value) = decoded.filter(|&v| v >= 0) else {
                    return false;
                };
                (value, Some(bytes.into_owned()))
            }
            None => (0, None),
        };
        self.total_supply = supply;
        self.total_supply_prev_raw = Some(prev_raw);
        true
    }

    fn is_plain_account(
        &mut self,
        snapshot: &PersistenceDataCache,
        native_services: &EngineNativeServices,
        account: &UInt160,
    ) -> Result<bool, String> {
        if let Some(&is_plain) = self.plain_accounts.get(account) {
            return Ok(is_plain);
        }
        if native_services.registry.get(account).is_some() {
            self.plain_accounts.insert(*account, false);
            return Ok(false);
        }
        let is_contract = ContractManagement::is_contract(snapshot, account)
            .map_err(|error| error.to_string())?;
        let is_plain = !is_contract;
        self.plain_accounts.insert(*account, is_plain);
        Ok(is_plain)
    }

    fn read_scratch_account_idx(
        &mut self,
        snapshot: &PersistenceDataCache,
        account: &UInt160,
    ) -> Option<usize> {
        if let Some(&idx) = self.scratch_account_index.get(account) {
            return Some(idx);
        }
        let entry = if let Some(&entry) = self.accounts.get(account) {
            entry
        } else {
            let (balance, existed_in_store, prev_raw) =
                match snapshot.try_get(&GasToken::account_key(account)) {
                    Some(item) => {
                        let bytes = item.value_bytes();
                        let balance = GasToken::decode_account_balance_i128_fast(bytes.as_ref())?;
                        if balance < 0 {
                            return None;
                        }
                        (balance, true, Some(bytes.into_owned()))
                    }
                    None => (0, false, None),
                };
            self.account_prev_raw.insert(*account, prev_raw);
            let entry = AccountEntry {
                balance,
                existed_in_store,
                dirty: false,
            };
            self.accounts.insert(*account, entry);
            entry
        };
        let idx = self.scratch_accounts.len();
        self.scratch_accounts.push((*account, entry));
        self.scratch_account_index.insert(*account, idx);
        Some(idx)
    }

    fn prepare_and_simulate_block(
        &mut self,
        snapshot: &PersistenceDataCache,
        native_services: &EngineNativeServices,
        block: &Block,
        capture_receipts: bool,
        check_seen_tx_hashes: bool,
        state_root_target: FastBlockStateRootTarget<'_, '_, '_>,
        state_reads: Option<&neo_storage::BlockStateReadsCollector>,
    ) -> Result<bool, String> {
        let block_index = block.index();
        let has_activation = block_index <= self.max_activation_height
            && self.activation_heights.binary_search(&block_index).is_ok();
        if block_index == 0
            || block.transactions.is_empty()
            || (block.header.version() == 1
                && !block.header.witness.verification_script().is_empty())
            || usize::from(block.header.primary_index()) >= self.validators_script_hashes.len()
            || has_activation
            || is_hardfork_enabled_precomputed(
                &self.config_hardfork_heights,
                &self.policy_hardfork_heights,
                self.last_config_managed_height,
                Hardfork::HfFaun,
                block_index,
            ) != self.faun_enabled
            || is_hardfork_enabled_precomputed(
                &self.config_hardfork_heights,
                &self.policy_hardfork_heights,
                self.last_config_managed_height,
                Hardfork::HfHuyao,
                block_index,
            ) != self.huyao_enabled
            || (self.huyao_enabled && !self.temp_storage_empty)
            || GasToken::has_watched_account()
        {
            return Ok(false);
        }

        // Preserve any previous committee write in deferred mode? In deferred mode, a
        // previous refresh write is already recorded in `dirty_committee_refresh` and does
        // not mutate committee membership (`committee_unchanged == true`).
        self.scratch_accounts.clear();
        self.scratch_account_index.clear();
        self.scratch_actions.clear();
        self.scratch_tx_hashes.clear();
        self.scratch_tx_hash_set.clear();
        self.scratch_voter_deltas.clear();

        // Check committee refresh if this height triggers NeoToken::OnPersist / PostPersist.
        let mut new_committee_write: Option<(StorageKey, Vec<u8>)> = None;
        if NeoToken::should_refresh_committee_at(block_index, self.committee_count) {
            let gorgon_enabled = is_hardfork_enabled_precomputed(
                &self.config_hardfork_heights,
                &self.policy_hardfork_heights,
                self.last_config_managed_height,
                Hardfork::HfGorgon,
                block_index,
            );
            let gas_per_block = self
                .neo
                .get_gas_per_block_snapshot(snapshot, block.index().saturating_add(1));
            let Some(plan) = self
                .neo
                .committee_refresh_plan_snapshot(
                    snapshot,
                    &self.settings,
                    &gas_per_block,
                    gorgon_enabled,
                )
                .map_err(|error| error.to_string())?
            else {
                return Ok(false);
            };
            if !plan.committee_unchanged {
                return Ok(false);
            }
            if !plan.skip_committee_write {
                new_committee_write = Some((plan.committee_key, plan.encoded_committee));
            }
            for (reward_key, delta) in plan.voter_reward_deltas {
                let current = if let Some(&cached) = self.voter_rewards.get(&reward_key) {
                    cached
                } else {
                    let Some(val) = NeoToken::read_non_negative_i128(snapshot, &reward_key) else {
                        return Ok(false);
                    };
                    self.voter_rewards.insert(reward_key.clone(), val);
                    val
                };
                let Some(updated) = current.checked_add(delta) else {
                    return Ok(false);
                };
                self.scratch_voter_deltas.push((reward_key, updated));
            }
        }

        // Parse & validate all transactions before mutating scratch balances.
        let scale = FEMTO_PER_DATOSHI;
        for tx in &block.transactions {
            if !tx.attributes().is_empty() {
                return Ok(false);
            }
            let Some(sender) = tx.sender() else {
                return Ok(false);
            };
            if tx.system_fee() < 0 || tx.network_fee() < 0 {
                return Ok(false);
            }
            if tx.system_fee() > neo_execution::application_engine::MAX_GAS {
                return Ok(false);
            }
            let Some(fee_amount) = i128::from(tx.system_fee()).checked_mul(scale) else {
                return Ok(false);
            };
            let tx_hash = tx.try_hash().map_err(|error| error.to_string())?;
            if !self.scratch_tx_hash_set.insert(tx_hash)
                || (check_seen_tx_hashes && self.seen_tx_hashes.contains(&tx_hash))
            {
                return Ok(false);
            }
            self.scratch_tx_hashes.push(tx_hash);

            let script = tx.script();
            let action = if script.len() == 1 && script[0] == OpCode::RET.byte() {
                if 1 > self.max_instructions || fee_amount < self.ret_only_femto {
                    return Ok(false);
                }
                ParsedTxAction::TrivialRet {
                    required_femto: self.ret_only_femto,
                }
            } else if let Some(trivial) = parse_trivial_ret_script(script) {
                let required_instructions =
                    u64::from(trivial.nop_count) + u64::from(trivial.has_ret);
                if required_instructions > self.max_instructions {
                    return Ok(false);
                }
                let required_femto =
                    compute_trivial_ret_femto(trivial, self.exec_fee_factor, self.huyao_enabled);
                if fee_amount < required_femto {
                    return Ok(false);
                }
                ParsedTxAction::TrivialRet { required_femto }
            } else if let Some(params) = parse_relaxed_fast_path_candidate(script) {
                if !self.validate_gas_transfer_tx(tx, &params, fee_amount, capture_receipts)? {
                    return Ok(false);
                }
                let Ok(from) = UInt160::from_bytes(params.from_bytes()) else {
                    return Ok(false);
                };
                let Ok(to) = UInt160::from_bytes(params.to_bytes()) else {
                    return Ok(false);
                };
                let Some(amount) = params.amount_i128().filter(|&v| v >= 0) else {
                    return Ok(false);
                };
                if capture_receipts && i64::try_from(amount).is_err() {
                    return Ok(false);
                }
                if !self.is_plain_account(snapshot, native_services, &from)?
                    || !self.is_plain_account(snapshot, native_services, &to)?
                {
                    return Ok(false);
                }
                let required_femto = compute_relaxed_nep17_transfer_femto(
                    &params,
                    self.gas_transfer_cpu_fee,
                    self.gas_transfer_storage_fee,
                    self.exec_fee_factor,
                    self.storage_price,
                    self.huyao_enabled,
                    self.huyao_enabled,
                );
                let Some(required_femto) = required_femto else {
                    return Ok(false);
                };
                if fee_amount < required_femto {
                    return Ok(false);
                }
                ParsedTxAction::SimpleGasTransfer {
                    from,
                    to,
                    amount,
                    required_femto,
                    has_assert: params.tail.has_assert(),
                }
            } else {
                return Ok(false);
            };

            let total_fee = i128::from(tx.system_fee()) + i128::from(tx.network_fee());
            if capture_receipts && total_fee > 0 && i64::try_from(total_fee).is_err() {
                return Ok(false);
            }
            self.scratch_actions
                .push((tx_hash, sender, total_fee, action));
        }

        // Capture exact point reads (including intra-block zero-to-nonzero transitions)
        // when `state_reads` collection is enabled, flushed only if the block commits.
        let mut recorded_reads: Option<Vec<(StorageKey, [u8; 32], usize)>> =
            state_reads.is_some().then(Vec::new);
        let record_account_read = |reads: &mut Option<Vec<(StorageKey, [u8; 32], usize)>>,
                                   addr: &UInt160,
                                   balance: i128| {
            if let Some(vec) = reads.as_mut()
                && balance > 0
            {
                let (buf, len) = GasToken::encode_account_state_i128_fast(balance);
                let mut padded = [0u8; 32];
                padded[..len].copy_from_slice(&buf[..len]);
                vec.push((GasToken::account_key(addr), padded, len));
            }
        };
        let record_supply_read = |reads: &mut Option<Vec<(StorageKey, [u8; 32], usize)>>,
                                  supply: i128| {
            if let Some(vec) = reads.as_mut()
                && supply > 0
            {
                let (buf, len) = GasToken::encode_i128_signed_le(supply);
                let mut padded = [0u8; 32];
                padded[..len].copy_from_slice(&buf[..len]);
                vec.push((
                    StorageKey::from_bytes(&GasToken::raw_total_supply_key()),
                    padded,
                    len,
                ));
            }
        };

        // Simulate GasToken::OnPersist (burns + primary validator net fee mint).
        let mut scratch_supply = self.total_supply;
        let mut total_network_fee: i64 = 0;
        for (idx, tx) in block.transactions.iter().enumerate() {
            let (_, sender, total_fee, _) = self.scratch_actions[idx];
            if total_fee > 0 {
                let Some(entry_idx) = self.read_scratch_account_idx(snapshot, &sender) else {
                    return Ok(false);
                };
                let balance = self.scratch_accounts[entry_idx].1.balance;
                if balance < total_fee || scratch_supply < total_fee {
                    return Ok(false);
                }
                record_account_read(&mut recorded_reads, &sender, balance);
                record_supply_read(&mut recorded_reads, scratch_supply);
                self.scratch_accounts[entry_idx].1.balance = balance - total_fee;
                self.scratch_accounts[entry_idx].1.dirty = true;
                scratch_supply -= total_fee;
            }
            let Some(next_net) = total_network_fee.checked_add(tx.network_fee()) else {
                return Ok(false);
            };
            total_network_fee = next_net;
        }
        if total_network_fee < 0 {
            return Ok(false);
        }
        let net_fee_i128 = i128::from(total_network_fee);
        let primary_idx = usize::from(block.header.primary_index());
        let Some(&primary_recipient) = self.validators_script_hashes.get(primary_idx) else {
            return Ok(false);
        };
        let net_fee_recipient = (net_fee_i128 > 0).then_some(primary_recipient);
        if let Some(recipient) = net_fee_recipient {
            let Some(entry_idx) = self.read_scratch_account_idx(snapshot, &recipient) else {
                return Ok(false);
            };
            let recipient_balance = self.scratch_accounts[entry_idx].1.balance;
            let Some(new_bal) = recipient_balance.checked_add(net_fee_i128) else {
                return Ok(false);
            };
            let Some(next_sup) = scratch_supply.checked_add(net_fee_i128) else {
                return Ok(false);
            };
            record_account_read(&mut recorded_reads, &recipient, recipient_balance);
            record_supply_read(&mut recorded_reads, scratch_supply);
            self.scratch_accounts[entry_idx].1.balance = new_bal;
            self.scratch_accounts[entry_idx].1.dirty = true;
            scratch_supply = next_sup;
        }

        // Simulate Application transactions in block order (zero speculative aborts,
        // matching DAG-partitioned Block-STM execution).
        self.scratch_written_accounts.clear();
        for idx in 0..self.scratch_actions.len() {
            let action = self.scratch_actions[idx].3.clone();
            if let ParsedTxAction::SimpleGasTransfer {
                from, to, amount, ..
            } = action
            {
                let Some(from_idx) = self.read_scratch_account_idx(snapshot, &from) else {
                    return Ok(false);
                };
                let from_balance = self.scratch_accounts[from_idx].1.balance;
                if from_balance < amount {
                    return Ok(false);
                }
                record_account_read(&mut recorded_reads, &from, from_balance);
                if from == to {
                    if compute_plain_gas_transfer_balances(
                        &from,
                        &to,
                        from_balance,
                        from_balance,
                        amount,
                    )
                    .is_none()
                    {
                        return Ok(false);
                    }
                } else if amount > 0 {
                    let Some(to_idx) = self.read_scratch_account_idx(snapshot, &to) else {
                        return Ok(false);
                    };
                    let to_balance = self.scratch_accounts[to_idx].1.balance;
                    let Some((new_from, Some(new_to))) = compute_plain_gas_transfer_balances(
                        &from,
                        &to,
                        from_balance,
                        to_balance,
                        amount,
                    ) else {
                        return Ok(false);
                    };
                    record_account_read(&mut recorded_reads, &to, to_balance);
                    self.scratch_accounts[from_idx].1.balance = new_from;
                    self.scratch_accounts[from_idx].1.dirty = true;
                    self.scratch_accounts[to_idx].1.balance = new_to;
                    self.scratch_accounts[to_idx].1.dirty = true;
                }
            }
        }
        self.last_block_parallel_conflicts = 0;

        // Simulate NeoToken::PostPersist committee reward.
        let committee_reward_account = (self.committee_reward > 0).then(|| {
            let reward_index = (block.index() as usize) % self.committee_count;
            self.committee_script_hashes[reward_index]
        });
        if let Some(reward_account) = committee_reward_account {
            if capture_receipts && i64::try_from(self.committee_reward).is_err() {
                return Ok(false);
            }
            let Some(entry_idx) = self.read_scratch_account_idx(snapshot, &reward_account) else {
                return Ok(false);
            };
            let reward_balance = self.scratch_accounts[entry_idx].1.balance;
            let Some(new_bal) = reward_balance.checked_add(self.committee_reward) else {
                return Ok(false);
            };
            let Some(next_sup) = scratch_supply.checked_add(self.committee_reward) else {
                return Ok(false);
            };
            record_account_read(&mut recorded_reads, &reward_account, reward_balance);
            record_supply_read(&mut recorded_reads, scratch_supply);
            self.scratch_accounts[entry_idx].1.balance = new_bal;
            self.scratch_accounts[entry_idx].1.dirty = true;
            scratch_supply = next_sup;
        }

        let mut pending_prev_updates: Vec<(PrevRawSlot, Option<Vec<u8>>)> = Vec::new();
        let preserve_prev_raw = matches!(state_root_target, FastBlockStateRootTarget::Async { .. });
        match state_root_target {
            FastBlockStateRootTarget::None => {}
            FastBlockStateRootTarget::SyncSession(session) => {
                let mut changes: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::with_capacity(
                    self.scratch_accounts.len() + 2 + self.scratch_voter_deltas.len(),
                );
                for (addr, entry) in &self.scratch_accounts {
                    if !entry.dirty {
                        continue;
                    }
                    let prev_balance = self.accounts.get(addr).map_or(0, |slot| slot.balance);
                    if entry.balance == prev_balance {
                        continue;
                    }
                    if entry.balance == 0 {
                        changes.push((GasToken::raw_account_key(addr).to_vec(), None));
                    } else {
                        let (buf, len) = GasToken::encode_account_state_i128_fast(entry.balance);
                        changes.push((
                            GasToken::raw_account_key(addr).to_vec(),
                            Some(buf[..len].to_vec()),
                        ));
                    }
                }
                if scratch_supply != self.total_supply {
                    let (buf, len) = GasToken::encode_i128_signed_le(scratch_supply);
                    changes.push((
                        GasToken::raw_total_supply_key().to_vec(),
                        Some(buf[..len].to_vec()),
                    ));
                }
                if let Some((ref committee_key, ref encoded_committee)) = new_committee_write {
                    changes.push((committee_key.to_array(), Some(encoded_committee.clone())));
                }
                for (reward_key, updated) in &self.scratch_voter_deltas {
                    let (buf, len) = GasToken::encode_i128_signed_le(*updated);
                    changes.push((reward_key.to_array(), Some(buf[..len].to_vec())));
                }
                if changes.len() > 1 {
                    changes.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                }
                if !session
                    .advance_block_changes(block_index, &changes, false)
                    .map_err(|error| error.to_string())?
                {
                    return Ok(false);
                }
            }
            FastBlockStateRootTarget::Async {
                handlers,
                need_reverse,
                block_hash,
            } => {
                let mut entries: Vec<(Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)> =
                    Vec::with_capacity(
                        self.scratch_accounts.len() + 2 + self.scratch_voter_deltas.len(),
                    );
                for (addr, entry) in &self.scratch_accounts {
                    if !entry.dirty {
                        continue;
                    }
                    let prev_balance = self.accounts.get(addr).map_or(0, |slot| slot.balance);
                    if entry.balance == prev_balance {
                        continue;
                    }
                    let new_val = if entry.balance == 0 {
                        None
                    } else {
                        let (buf, len) = GasToken::encode_account_state_i128_fast(entry.balance);
                        Some(buf[..len].to_vec())
                    };
                    let prev_val = if need_reverse {
                        if let Some(cached) = self.account_prev_raw.get(addr) {
                            cached.clone()
                        } else {
                            let loaded = snapshot
                                .try_get(&GasToken::account_key(addr))
                                .map(|i| i.value_bytes().into_owned());
                            self.account_prev_raw.insert(*addr, loaded.clone());
                            loaded
                        }
                    } else {
                        None
                    };
                    if need_reverse {
                        pending_prev_updates.push((PrevRawSlot::Account(*addr), new_val.clone()));
                    }
                    entries.push((GasToken::raw_account_key(addr).to_vec(), new_val, prev_val));
                }
                if scratch_supply != self.total_supply {
                    let (buf, len) = GasToken::encode_i128_signed_le(scratch_supply);
                    let new_val = Some(buf[..len].to_vec());
                    let prev_val = if need_reverse {
                        if let Some(cached) = &self.total_supply_prev_raw {
                            cached.clone()
                        } else {
                            let key = StorageKey::from_bytes(&GasToken::raw_total_supply_key());
                            let loaded =
                                snapshot.try_get(&key).map(|i| i.value_bytes().into_owned());
                            self.total_supply_prev_raw = Some(loaded.clone());
                            loaded
                        }
                    } else {
                        None
                    };
                    if need_reverse {
                        pending_prev_updates.push((PrevRawSlot::TotalSupply, new_val.clone()));
                    }
                    entries.push((GasToken::raw_total_supply_key().to_vec(), new_val, prev_val));
                }
                if let Some((ref committee_key, ref encoded_committee)) = new_committee_write {
                    let new_val = Some(encoded_committee.clone());
                    let prev_val = if need_reverse {
                        if let Some(cached) = &self.committee_prev_raw {
                            cached.clone()
                        } else {
                            let loaded = snapshot
                                .try_get(committee_key)
                                .map(|i| i.value_bytes().into_owned());
                            self.committee_prev_raw = Some(loaded.clone());
                            loaded
                        }
                    } else {
                        None
                    };
                    if need_reverse {
                        pending_prev_updates.push((PrevRawSlot::Committee, new_val.clone()));
                    }
                    entries.push((committee_key.to_array(), new_val, prev_val));
                }
                for (reward_key, updated) in &self.scratch_voter_deltas {
                    let (buf, len) = GasToken::encode_i128_signed_le(*updated);
                    let new_val = Some(buf[..len].to_vec());
                    let prev_val = if need_reverse {
                        if let Some(cached) = self.voter_prev_raw.get(reward_key) {
                            cached.clone()
                        } else {
                            let loaded = snapshot
                                .try_get(reward_key)
                                .map(|i| i.value_bytes().into_owned());
                            self.voter_prev_raw
                                .insert(reward_key.clone(), loaded.clone());
                            loaded
                        }
                    } else {
                        None
                    };
                    if need_reverse {
                        pending_prev_updates
                            .push((PrevRawSlot::Voter(reward_key.clone()), new_val.clone()));
                    }
                    entries.push((reward_key.to_array(), new_val, prev_val));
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
                        block_index,
                        block_hash,
                        snapshot,
                        changes,
                        reverse_changes,
                    )
                    .map_err(|error| error.to_string())?;
            }
        }

        if preserve_prev_raw {
            for (slot, val) in pending_prev_updates {
                match slot {
                    PrevRawSlot::Account(addr) => {
                        self.account_prev_raw.insert(addr, val);
                    }
                    PrevRawSlot::TotalSupply => {
                        self.total_supply_prev_raw = Some(val);
                    }
                    PrevRawSlot::Committee => {
                        self.committee_prev_raw = Some(val);
                    }
                    PrevRawSlot::Voter(key) => {
                        self.voter_prev_raw.insert(key, val);
                    }
                }
            }
        } else {
            if new_committee_write.is_some() {
                self.committee_prev_raw = None;
            }
            for (key, _) in &self.scratch_voter_deltas {
                self.voter_prev_raw.remove(key);
            }
        }

        if let (Some(collector), Some(reads)) = (state_reads, recorded_reads) {
            // Flush recorded GasToken `STStorage` point reads in exact canonical
            // execution order (preserving first-seen-wins semantics, including
            // intra-block zero-to-nonzero transitions).
            for (key, buf, len) in reads {
                collector.record_bytes(&key, &buf[..len]);
            }
        }

        if let Some(write) = new_committee_write {
            self.dirty_committee_refresh = Some(write);
        }
        // Commit validated scratch state updates to self; deferred vs immediate commit callers
        // flush `self.dirty_account_addrs` and non-account dirty flags accordingly.
        for (addr, entry) in self.scratch_accounts.drain(..) {
            if entry.dirty {
                match self.accounts.get_mut(&addr) {
                    Some(slot) => {
                        let was_dirty = slot.dirty;
                        *slot = entry;
                        if !was_dirty {
                            self.dirty_account_addrs.push(addr);
                        }
                    }
                    None => {
                        self.accounts.insert(addr, entry);
                        self.dirty_account_addrs.push(addr);
                    }
                }
            }
        }
        let supply_changed = scratch_supply != self.total_supply;
        self.total_supply = scratch_supply;
        if supply_changed {
            self.dirty_total_supply = true;
        }
        for (key, updated) in self.scratch_voter_deltas.drain(..) {
            self.voter_rewards.insert(key.clone(), updated);
            self.dirty_voter_rewards.insert(key);
        }

        Ok(true)
    }

    fn validate_gas_transfer_tx(
        &self,
        tx: &neo_protocol::payloads::Transaction,
        params: &RelaxedTransferParams,
        _fee_amount: i128,
        _capture_receipts: bool,
    ) -> Result<bool, String> {
        let Ok(contract_hash) = UInt160::from_bytes(params.contract_hash_bytes()) else {
            return Ok(false);
        };
        if contract_hash != self.gas_hash {
            return Ok(false);
        }
        let Ok(from) = UInt160::from_bytes(params.from_bytes()) else {
            return Ok(false);
        };
        if !matches!(
            is_gas_transfer_witness_authorized(tx, &from, &self.gas_hash),
            Some(true)
        ) {
            return Ok(false);
        }
        let required_instructions =
            params.entry_instruction_count as u64 + NATIVE_METHOD_ENTRY_INSTRUCTIONS;
        Ok(required_instructions <= self.max_instructions)
    }

    fn stage_deferred_ledger_writes(
        &mut self,
        block: &Block,
        block_hash: &UInt256,
    ) -> Result<(), String> {
        let tx_vm_state = if self.huyao_enabled {
            VmState::HALT
        } else {
            VmState::NONE
        };
        let ((raw_hash_key, raw_hash_val), (raw_block_key, raw_block_val)) = self
            .ledger
            .encode_block_raw_entries(&block.header, block_hash, &self.scratch_tx_hashes)
            .map_err(|error| error.to_string())?;
        self.pending_raw_ledger_writes
            .push(&raw_hash_key, &raw_hash_val);
        self.pending_raw_ledger_writes
            .push(&raw_block_key, &raw_block_val);
        for (tx, &tx_hash) in block.transactions.iter().zip(self.scratch_tx_hashes.iter()) {
            let (tx_key, tx_val) = self
                .ledger
                .encode_transaction_raw_entry(tx, &tx_hash, block.index(), tx_vm_state)
                .map_err(|error| error.to_string())?;
            self.pending_raw_ledger_writes.push(&tx_key, &tx_val);
        }
        self.seen_tx_hashes
            .extend(self.scratch_tx_hashes.iter().copied());
        self.last_current_block = Some((*block_hash, block.index()));
        Ok(())
    }

    pub(super) fn apply_block_for_async_pipeline(
        &mut self,
        snapshot: &PersistenceDataCache,
        native_services: &EngineNativeServices,
        handlers: &crate::state_service::StateServiceCommitHandlers,
        need_reverse: bool,
        block: &Block,
        block_hash: &UInt256,
        execution_stats: &ExecutionStats,
        state_reads: Option<&neo_storage::BlockStateReadsCollector>,
    ) -> Result<bool, String> {
        if !self.prepare_and_simulate_block(
            snapshot,
            native_services,
            block,
            false,
            true,
            FastBlockStateRootTarget::Async {
                handlers,
                need_reverse,
                block_hash: *block_hash,
            },
            state_reads,
        )? {
            return Ok(false);
        }
        self.stage_deferred_ledger_writes(block, block_hash)?;
        for (_, _, _, action) in &self.scratch_actions {
            if matches!(action, ParsedTxAction::SimpleGasTransfer { .. }) {
                execution_stats.record_direct_transfer_attempt();
            }
        }
        Ok(true)
    }

    pub(super) fn apply_block_for_state_root_session(
        &mut self,
        snapshot: &PersistenceDataCache,
        native_services: &EngineNativeServices,
        session: &mut crate::state_service::StateRootBatchSession<'_, '_>,
        block: &Block,
        block_hash: &UInt256,
        execution_stats: &ExecutionStats,
        state_reads: Option<&neo_storage::BlockStateReadsCollector>,
    ) -> Result<bool, String> {
        if !self.prepare_and_simulate_block(
            snapshot,
            native_services,
            block,
            false,
            true,
            FastBlockStateRootTarget::SyncSession(session),
            state_reads,
        )? {
            return Ok(false);
        }
        self.stage_deferred_ledger_writes(block, block_hash)?;
        for (_, _, _, action) in &self.scratch_actions {
            if matches!(action, ParsedTxAction::SimpleGasTransfer { .. }) {
                execution_stats.record_direct_transfer_attempt();
            }
        }
        Ok(true)
    }

    pub(super) fn apply_block_deferred(
        &mut self,
        snapshot: &PersistenceDataCache,
        native_services: &EngineNativeServices,
        block: &Block,
        block_hash: &UInt256,
        execution_stats: &ExecutionStats,
        state_reads: Option<&neo_storage::BlockStateReadsCollector>,
    ) -> Result<bool, String> {
        if !self.prepare_and_simulate_block(
            snapshot,
            native_services,
            block,
            false,
            true,
            FastBlockStateRootTarget::None,
            state_reads,
        )? {
            return Ok(false);
        }
        self.stage_deferred_ledger_writes(block, block_hash)?;
        for (_, _, _, action) in &self.scratch_actions {
            if matches!(action, ParsedTxAction::SimpleGasTransfer { .. }) {
                execution_stats.record_direct_transfer_attempt();
            }
        }
        Ok(true)
    }

    fn read_cached_scratch_account_idx(&mut self, account: &UInt160) -> Option<usize> {
        if let Some(&idx) = self.scratch_account_index.get(account) {
            return Some(idx);
        }
        let &entry = self.accounts.get(account)?;
        if !self.account_prev_raw.contains_key(account) {
            return None;
        }
        let idx = self.scratch_accounts.len();
        self.scratch_accounts.push((*account, entry));
        self.scratch_account_index.insert(*account, idx);
        Some(idx)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_apply_direct_with_state_service(
        &mut self,
        store: &dyn Store,
        handlers: &crate::state_service::StateServiceCommitHandlers,
        state_store: Option<Arc<dyn crate::state_service::StateStoreService>>,
        block: &Block,
        block_hash: &UInt256,
        capture_receipts: bool,
        execution_stats: &ExecutionStats,
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        let block_index = block.index();
        let has_activation = block_index <= self.max_activation_height
            && self.activation_heights.binary_search(&block_index).is_ok();
        if block_index == 0
            || block.transactions.is_empty()
            || (block.header.version() == 1
                && !block.header.witness.verification_script().is_empty())
            || usize::from(block.header.primary_index()) >= self.validators_script_hashes.len()
            || has_activation
            || NeoToken::should_refresh_committee_at(block_index, self.committee_count)
            || !self.can_reuse_at_height(block_index)
            || self.total_supply_prev_raw.is_none()
        {
            return Ok(None);
        }

        self.scratch_accounts.clear();
        self.scratch_account_index.clear();
        self.scratch_actions.clear();
        self.scratch_tx_hashes.clear();
        self.scratch_tx_hash_set.clear();
        self.scratch_voter_deltas.clear();

        let scale = FEMTO_PER_DATOSHI;
        for tx in &block.transactions {
            if !tx.attributes().is_empty() {
                return Ok(None);
            }
            let Some(sender) = tx.sender() else {
                return Ok(None);
            };
            if tx.system_fee() < 0 || tx.network_fee() < 0 {
                return Ok(None);
            }
            if tx.system_fee() > neo_execution::application_engine::MAX_GAS {
                return Ok(None);
            }
            let Some(fee_amount) = i128::from(tx.system_fee()).checked_mul(scale) else {
                return Ok(None);
            };
            let tx_hash = tx.try_hash().map_err(|error| error.to_string())?;
            if !self.scratch_tx_hash_set.insert(tx_hash) {
                return Ok(None);
            }
            self.scratch_tx_hashes.push(tx_hash);

            let script = tx.script();
            let action = if script.len() == 1 && script[0] == OpCode::RET.byte() {
                if 1 > self.max_instructions || fee_amount < self.ret_only_femto {
                    return Ok(None);
                }
                ParsedTxAction::TrivialRet {
                    required_femto: self.ret_only_femto,
                }
            } else if let Some(trivial) = parse_trivial_ret_script(script) {
                let required_instructions =
                    u64::from(trivial.nop_count) + u64::from(trivial.has_ret);
                if required_instructions > self.max_instructions {
                    return Ok(None);
                }
                let required_femto =
                    compute_trivial_ret_femto(trivial, self.exec_fee_factor, self.huyao_enabled);
                if fee_amount < required_femto {
                    return Ok(None);
                }
                ParsedTxAction::TrivialRet { required_femto }
            } else if let Some(params) = parse_relaxed_fast_path_candidate(script) {
                if !self.validate_gas_transfer_tx(tx, &params, fee_amount, capture_receipts)? {
                    return Ok(None);
                }
                let Ok(from) = UInt160::from_bytes(params.from_bytes()) else {
                    return Ok(None);
                };
                let Ok(to) = UInt160::from_bytes(params.to_bytes()) else {
                    return Ok(None);
                };
                let Some(amount) = params.amount_i128().filter(|&v| v >= 0) else {
                    return Ok(None);
                };
                if capture_receipts && i64::try_from(amount).is_err() {
                    return Ok(None);
                }
                if self.plain_accounts.get(&from) != Some(&true)
                    || self.plain_accounts.get(&to) != Some(&true)
                {
                    return Ok(None);
                }
                let Some(required_femto) = compute_relaxed_nep17_transfer_femto(
                    &params,
                    self.gas_transfer_cpu_fee,
                    self.gas_transfer_storage_fee,
                    self.exec_fee_factor,
                    self.storage_price,
                    self.huyao_enabled,
                    self.huyao_enabled,
                ) else {
                    return Ok(None);
                };
                if fee_amount < required_femto {
                    return Ok(None);
                }
                ParsedTxAction::SimpleGasTransfer {
                    from,
                    to,
                    amount,
                    required_femto,
                    has_assert: params.tail.has_assert(),
                }
            } else {
                return Ok(None);
            };

            let total_fee = i128::from(tx.system_fee()) + i128::from(tx.network_fee());
            if capture_receipts && total_fee > 0 && i64::try_from(total_fee).is_err() {
                return Ok(None);
            }
            self.scratch_actions
                .push((tx_hash, sender, total_fee, action));
        }

        // Simulate GasToken::OnPersist.
        let mut scratch_supply = self.total_supply;
        let mut total_network_fee: i64 = 0;
        for (idx, tx) in block.transactions.iter().enumerate() {
            let (_, sender, total_fee, _) = self.scratch_actions[idx];
            if total_fee > 0 {
                let Some(entry_idx) = self.read_cached_scratch_account_idx(&sender) else {
                    return Ok(None);
                };
                let balance = self.scratch_accounts[entry_idx].1.balance;
                if balance < total_fee || scratch_supply < total_fee {
                    return Ok(None);
                }
                self.scratch_accounts[entry_idx].1.balance = balance - total_fee;
                self.scratch_accounts[entry_idx].1.dirty = true;
                scratch_supply -= total_fee;
            }
            let Some(next_net) = total_network_fee.checked_add(tx.network_fee()) else {
                return Ok(None);
            };
            total_network_fee = next_net;
        }
        if total_network_fee < 0 {
            return Ok(None);
        }
        let net_fee_i128 = i128::from(total_network_fee);
        let primary_idx = usize::from(block.header.primary_index());
        let Some(&primary_recipient) = self.validators_script_hashes.get(primary_idx) else {
            return Ok(None);
        };
        if net_fee_i128 > 0 {
            let Some(entry_idx) = self.read_cached_scratch_account_idx(&primary_recipient) else {
                return Ok(None);
            };
            let recipient_balance = self.scratch_accounts[entry_idx].1.balance;
            let Some(new_bal) = recipient_balance.checked_add(net_fee_i128) else {
                return Ok(None);
            };
            let Some(next_sup) = scratch_supply.checked_add(net_fee_i128) else {
                return Ok(None);
            };
            self.scratch_accounts[entry_idx].1.balance = new_bal;
            self.scratch_accounts[entry_idx].1.dirty = true;
            scratch_supply = next_sup;
        }

        // Simulate Application transactions.
        for idx in 0..self.scratch_actions.len() {
            if let ParsedTxAction::SimpleGasTransfer {
                from, to, amount, ..
            } = self.scratch_actions[idx].3
            {
                let Some(from_idx) = self.read_cached_scratch_account_idx(&from) else {
                    return Ok(None);
                };
                let from_balance = self.scratch_accounts[from_idx].1.balance;
                if from_balance < amount {
                    return Ok(None);
                }
                if from == to {
                    if compute_plain_gas_transfer_balances(
                        &from,
                        &to,
                        from_balance,
                        from_balance,
                        amount,
                    )
                    .is_none()
                    {
                        return Ok(None);
                    }
                } else if amount > 0 {
                    let Some(to_idx) = self.read_cached_scratch_account_idx(&to) else {
                        return Ok(None);
                    };
                    let to_balance = self.scratch_accounts[to_idx].1.balance;
                    let Some((new_from, Some(new_to))) = compute_plain_gas_transfer_balances(
                        &from,
                        &to,
                        from_balance,
                        to_balance,
                        amount,
                    ) else {
                        return Ok(None);
                    };
                    self.scratch_accounts[from_idx].1.balance = new_from;
                    self.scratch_accounts[from_idx].1.dirty = true;
                    self.scratch_accounts[to_idx].1.balance = new_to;
                    self.scratch_accounts[to_idx].1.dirty = true;
                }
            }
        }
        self.last_block_parallel_conflicts = 0;

        // Simulate NeoToken::PostPersist committee reward.
        if self.committee_reward > 0 {
            if capture_receipts && i64::try_from(self.committee_reward).is_err() {
                return Ok(None);
            }
            let reward_index = (block_index as usize) % self.committee_count;
            let reward_account = self.committee_script_hashes[reward_index];
            let Some(entry_idx) = self.read_cached_scratch_account_idx(&reward_account) else {
                return Ok(None);
            };
            let reward_balance = self.scratch_accounts[entry_idx].1.balance;
            let Some(new_bal) = reward_balance.checked_add(self.committee_reward) else {
                return Ok(None);
            };
            let Some(next_sup) = scratch_supply.checked_add(self.committee_reward) else {
                return Ok(None);
            };
            self.scratch_accounts[entry_idx].1.balance = new_bal;
            self.scratch_accounts[entry_idx].1.dirty = true;
            scratch_supply = next_sup;
        }

        let mut contract_entries: Vec<(Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)> =
            Vec::with_capacity(self.scratch_accounts.len() + 1);
        let mut updated_account_raws: Vec<(UInt160, Option<Vec<u8>>)> =
            Vec::with_capacity(self.scratch_accounts.len());
        let mut updated_supply_raw: Option<Option<Vec<u8>>> = None;

        for (addr, entry) in &self.scratch_accounts {
            if !entry.dirty {
                continue;
            }
            let prev_balance = self.accounts.get(addr).map_or(0, |slot| slot.balance);
            if entry.balance == prev_balance {
                continue;
            }
            let new_val = if entry.balance == 0 {
                None
            } else {
                let (buf, len) = GasToken::encode_account_state_i128_fast(entry.balance);
                Some(buf[..len].to_vec())
            };
            let prev_val = self.account_prev_raw.get(addr).cloned().flatten();
            updated_account_raws.push((*addr, new_val.clone()));
            contract_entries.push((GasToken::raw_account_key(addr).to_vec(), new_val, prev_val));
        }
        if scratch_supply != self.total_supply {
            let (buf, len) = GasToken::encode_i128_signed_le(scratch_supply);
            let new_val = Some(buf[..len].to_vec());
            let prev_val = self.total_supply_prev_raw.clone().flatten();
            updated_supply_raw = Some(new_val.clone());
            contract_entries.push((GasToken::raw_total_supply_key().to_vec(), new_val, prev_val));
        }
        if contract_entries.len() > 1 {
            contract_entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        }

        let mut reverse_changes = Vec::with_capacity(contract_entries.len());
        let mut contract_mutations: Vec<(&[u8], Option<&[u8]>)> =
            Vec::with_capacity(contract_entries.len());
        for (key, new_val, prev_val) in &contract_entries {
            contract_mutations.push((key.as_slice(), new_val.as_deref()));
            reverse_changes.push((key.clone(), prev_val.clone()));
        }
        if reverse_changes.len() > 1 {
            reverse_changes.reverse();
        }

        self.scratch_direct_puts.clear();
        self.scratch_direct_deletes.clear();
        let Some(direct_commit) = handlers
            .stage_direct_pruned_block(
                block_index,
                &contract_mutations,
                reverse_changes,
                state_store,
                &mut self.scratch_direct_puts,
                &mut self.scratch_direct_deletes,
            )
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };

        let tx_vm_state = if self.huyao_enabled {
            VmState::HALT
        } else {
            VmState::NONE
        };
        let ((hash_key, hash_val), (block_key, block_val)) = self
            .ledger
            .encode_block_raw_entries(&block.header, block_hash, &self.scratch_tx_hashes)
            .map_err(|error| error.to_string())?;
        self.scratch_direct_puts.push(&hash_key, &hash_val);
        self.scratch_direct_puts.push(&block_key, &block_val);
        for (tx, &tx_hash) in block.transactions.iter().zip(self.scratch_tx_hashes.iter()) {
            let (tx_key, tx_val) = self
                .ledger
                .encode_transaction_raw_entry(tx, &tx_hash, block_index, tx_vm_state)
                .map_err(|error| error.to_string())?;
            self.scratch_direct_puts.push(&tx_key, &tx_val);
        }
        let (cur_key, cur_val) = self
            .ledger
            .encode_current_block_raw_entry(block_hash, block_index)
            .map_err(|error| error.to_string())?;
        self.scratch_direct_puts.push(&cur_key, &cur_val);
        for (key, new_val, _) in contract_entries {
            match new_val {
                Some(val) => self.scratch_direct_puts.push(&key, &val),
                None => self.scratch_direct_deletes.push(key),
            }
        }

        let Some(commit_result) = store.commit_raw_arena_and_deletes(
            &self.scratch_direct_puts,
            &self.scratch_direct_deletes,
            None,
        ) else {
            return Ok(None);
        };
        commit_result.map_err(|error| error.to_string())?;
        direct_commit.commit();

        for (addr, mut entry) in self.scratch_accounts.drain(..) {
            if entry.dirty {
                entry.dirty = false;
                entry.existed_in_store = entry.balance > 0;
                self.accounts.insert(addr, entry);
            }
        }
        for (addr, val) in updated_account_raws {
            self.account_prev_raw.insert(addr, val);
        }
        self.total_supply = scratch_supply;
        if let Some(supply_raw) = updated_supply_raw {
            self.total_supply_prev_raw = Some(supply_raw);
        }
        for (_, _, _, action) in &self.scratch_actions {
            if matches!(action, ParsedTxAction::SimpleGasTransfer { .. }) {
                execution_stats.record_direct_transfer_attempt();
            }
        }

        if !capture_receipts {
            return Ok(Some(Vec::new()));
        }
        Ok(Some(self.build_receipts(block)))
    }

    pub(super) fn apply_block_writes_with_receipts(
        &mut self,
        snapshot: &PersistenceDataCache,
        native_services: &EngineNativeServices,
        block: &Block,
        block_hash: &UInt256,
        capture_receipts: bool,
        raw_ledger: bool,
        execution_stats: &ExecutionStats,
        state_reads: Option<&neo_storage::BlockStateReadsCollector>,
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        if !self.prepare_and_simulate_block(
            snapshot,
            native_services,
            block,
            capture_receipts,
            false,
            FastBlockStateRootTarget::None,
            state_reads,
        )? {
            return Ok(None);
        }

        let tx_vm_state = if self.huyao_enabled {
            VmState::HALT
        } else {
            VmState::NONE
        };

        let mut tracked_writes = Vec::with_capacity(
            3 + self.dirty_account_addrs.len()
                + self.dirty_voter_rewards.len()
                + if raw_ledger {
                    0
                } else {
                    4 + block.transactions.len()
                },
        );
        let mut raw_writes = if raw_ledger {
            Vec::with_capacity(3 + block.transactions.len())
        } else {
            Vec::new()
        };

        if raw_ledger {
            let (hash_entry, block_entry) = self
                .ledger
                .encode_block_raw_entries(&block.header, block_hash, &self.scratch_tx_hashes)
                .map_err(|error| error.to_string())?;
            raw_writes.push(hash_entry);
            raw_writes.push(block_entry);
            for (tx, &tx_hash) in block.transactions.iter().zip(self.scratch_tx_hashes.iter()) {
                raw_writes.push(
                    self.ledger
                        .encode_transaction_raw_entry(tx, &tx_hash, block.index(), tx_vm_state)
                        .map_err(|error| error.to_string())?,
                );
            }
            raw_writes.push(
                self.ledger
                    .encode_current_block_raw_entry(block_hash, block.index())
                    .map_err(|error| error.to_string())?,
            );
        } else {
            let (hash_entry, block_entry) = self
                .ledger
                .encode_block_entries(&block.header, block_hash, &self.scratch_tx_hashes)
                .map_err(|error| error.to_string())?;
            tracked_writes.push(hash_entry);
            tracked_writes.push(block_entry);
            for (tx, &tx_hash) in block.transactions.iter().zip(self.scratch_tx_hashes.iter()) {
                tracked_writes.push(
                    self.ledger
                        .encode_transaction_entry(tx, &tx_hash, block.index(), tx_vm_state)
                        .map_err(|error| error.to_string())?,
                );
            }
            tracked_writes.push(
                self.ledger
                    .encode_current_block_entry(block_hash, block.index())
                    .map_err(|error| error.to_string())?,
            );
        }

        let mut delete_keys = Vec::new();
        self.collect_dirty_state_writes(&mut delete_keys, &mut tracked_writes);

        for key in delete_keys {
            snapshot
                .try_delete(&key)
                .map_err(|error| error.to_string())?;
        }
        if !tracked_writes.is_empty() {
            snapshot
                .try_update_batch_uncached(tracked_writes)
                .map_err(|error| error.to_string())?;
        }
        if !raw_writes.is_empty() {
            snapshot
                .stage_commit_only_raw_writes(raw_writes)
                .map_err(|error| error.to_string())?;
        }

        for (_, _, _, action) in &self.scratch_actions {
            if matches!(action, ParsedTxAction::SimpleGasTransfer { .. }) {
                execution_stats.record_direct_transfer_attempt();
            }
        }

        if !capture_receipts {
            return Ok(Some(Vec::new()));
        }

        Ok(Some(self.build_receipts(block)))
    }

    pub(super) fn flush_deferred_writes(
        &mut self,
        snapshot: &PersistenceDataCache,
        direct_raw_to_store: bool,
    ) -> Result<(), String> {
        if self.pending_raw_ledger_writes.is_empty()
            && self.last_current_block.is_none()
            && self.dirty_account_addrs.is_empty()
            && !self.dirty_total_supply
            && self.dirty_committee_refresh.is_none()
            && self.dirty_voter_rewards.is_empty()
        {
            return Ok(());
        }

        let raw_ledger = std::mem::take(&mut self.pending_raw_ledger_writes);
        self.seen_tx_hashes.clear();
        let extra_tracked = if direct_raw_to_store {
            0
        } else {
            raw_ledger.len()
        };
        let mut tracked_writes = Vec::with_capacity(
            2 + self.dirty_account_addrs.len() + self.dirty_voter_rewards.len() + extra_tracked,
        );
        let last_block_for_memo = self.last_current_block.take();
        if let Some((block_hash, index)) = last_block_for_memo {
            tracked_writes.push(
                self.ledger
                    .encode_current_block_entry(&block_hash, index)
                    .map_err(|error| error.to_string())?,
            );
        }

        let mut delete_keys = Vec::new();
        self.collect_dirty_state_writes(&mut delete_keys, &mut tracked_writes);

        for key in delete_keys {
            snapshot
                .try_delete(&key)
                .map_err(|error| error.to_string())?;
        }
        if direct_raw_to_store {
            if !tracked_writes.is_empty() {
                snapshot
                    .try_update_batch_uncached(tracked_writes)
                    .map_err(|error| error.to_string())?;
            }
            if !raw_ledger.is_empty() {
                snapshot
                    .stage_commit_only_raw_arena(raw_ledger)
                    .map_err(|error| error.to_string())?;
            }
        } else {
            for (raw_key, raw_val) in raw_ledger.iter() {
                tracked_writes.push((
                    StorageKey::from_bytes(raw_key),
                    StorageItem::from_slice(raw_val),
                ));
            }
            if !tracked_writes.is_empty() {
                snapshot
                    .try_update_batch_uncached(tracked_writes)
                    .map_err(|error| error.to_string())?;
            }
        }
        if let Some((block_hash, index)) = last_block_for_memo {
            NeoToken::advance_gas_per_block_memo(
                snapshot.store_token(),
                block_hash,
                index.saturating_add(1),
            );
        }
        Ok(())
    }

    fn collect_dirty_state_writes(
        &mut self,
        delete_keys: &mut Vec<StorageKey>,
        tracked_writes: &mut Vec<(StorageKey, StorageItem)>,
    ) {
        for addr in self.dirty_account_addrs.drain(..) {
            if let Some(entry) = self.accounts.get_mut(&addr)
                && entry.dirty
            {
                entry.dirty = false;
                if entry.balance == 0 {
                    if entry.existed_in_store {
                        delete_keys.push(GasToken::account_key(&addr));
                        entry.existed_in_store = false;
                    }
                    self.account_prev_raw.insert(addr, None);
                } else {
                    let encoded = GasToken::encode_account_entry_i128(&addr, entry.balance);
                    self.account_prev_raw
                        .insert(addr, Some(encoded.1.value().to_vec()));
                    tracked_writes.push(encoded);
                    entry.existed_in_store = true;
                }
            }
        }
        self.collect_non_account_dirty_writes(tracked_writes);
    }

    #[inline]
    fn collect_non_account_dirty_writes(
        &mut self,
        tracked_writes: &mut Vec<(StorageKey, StorageItem)>,
    ) {
        if self.dirty_total_supply {
            self.dirty_total_supply = false;
            let encoded = GasToken::encode_total_supply_entry_i128(self.total_supply);
            self.total_supply_prev_raw = Some(Some(encoded.1.value().to_vec()));
            tracked_writes.push(encoded);
        }
        if let Some((committee_key, encoded_committee)) = self.dirty_committee_refresh.take() {
            tracked_writes.push((committee_key, StorageItem::from_bytes(encoded_committee)));
        }
        for key in self.dirty_voter_rewards.drain() {
            if let Some(&updated) = self.voter_rewards.get(&key) {
                let (buf, len) = GasToken::encode_i128_signed_le(updated);
                tracked_writes.push((key, StorageItem::from_bytes(buf[..len].to_vec())));
            }
        }
    }

    fn build_receipts(&self, block: &Block) -> Vec<ApplicationExecuted> {
        let mut on_notifications = Vec::with_capacity(block.transactions.len() + 1);
        let mut total_network_fee: i64 = 0;

        for (idx, tx) in block.transactions.iter().enumerate() {
            let (_, sender, total_fee, _) = self.scratch_actions[idx];
            if total_fee > 0
                && let Some(notif) = make_gas_transfer_notification(
                    None,
                    self.gas_hash,
                    Some(&sender),
                    None,
                    total_fee,
                )
            {
                on_notifications.push(notif);
            }
            total_network_fee = total_network_fee.saturating_add(tx.network_fee());
        }
        if total_network_fee > 0 {
            let primary_idx = usize::from(block.header.primary_index());
            if let Some(recipient) = self.validators_script_hashes.get(primary_idx)
                && let Some(notif) = make_gas_transfer_notification(
                    None,
                    self.gas_hash,
                    None,
                    Some(recipient),
                    i128::from(total_network_fee),
                )
            {
                on_notifications.push(notif);
            }
        }

        let mut receipts = Vec::with_capacity(block.transactions.len() + 2);
        receipts.push(ApplicationExecuted::new(
            None,
            TriggerType::OnPersist,
            VmState::HALT,
            None,
            0,
            Vec::new(),
            on_notifications,
            Vec::new(),
        ));

        for (idx, tx) in block.transactions.iter().enumerate() {
            let mut shared_tx: Option<Arc<neo_protocol::payloads::Transaction>> = None;
            let (gas_consumed, result_stack, notifications) = match &self.scratch_actions[idx].3 {
                ParsedTxAction::TrivialRet { required_femto } => (
                    femto_to_datoshi_ceil(*required_femto),
                    Vec::new(),
                    Vec::new(),
                ),
                ParsedTxAction::SimpleGasTransfer {
                    from,
                    to,
                    amount,
                    required_femto,
                    has_assert,
                } => {
                    let tx_arc = Arc::new(tx.clone());
                    let tx_container: Arc<dyn Verifiable> = tx_arc.clone();
                    shared_tx = Some(tx_arc);
                    let stack = if *has_assert {
                        Vec::new()
                    } else {
                        vec![neo_vm::StackItem::from_bool(true)]
                    };
                    let notifications = make_gas_transfer_notification(
                        Some(&tx_container),
                        self.gas_hash,
                        Some(from),
                        Some(to),
                        *amount,
                    )
                    .into_iter()
                    .collect();
                    (femto_to_datoshi_ceil(*required_femto), stack, notifications)
                }
            };
            receipts.push(ApplicationExecuted::new(
                Some(shared_tx.unwrap_or_else(|| Arc::new(tx.clone()))),
                TriggerType::Application,
                VmState::HALT,
                None,
                gas_consumed,
                result_stack,
                notifications,
                Vec::new(),
            ));
        }

        let mut post_notifications = Vec::with_capacity(1);
        if self.committee_reward > 0 {
            let reward_index = (block.index() as usize) % self.committee_count;
            let reward_account = &self.committee_script_hashes[reward_index];
            if let Some(notif) = make_gas_transfer_notification(
                None,
                self.gas_hash,
                None,
                Some(reward_account),
                self.committee_reward,
            ) {
                post_notifications.push(notif);
            }
        }
        receipts.push(ApplicationExecuted::new(
            None,
            TriggerType::PostPersist,
            VmState::HALT,
            None,
            0,
            Vec::new(),
            post_notifications,
            Vec::new(),
        ));
        receipts
    }
}
