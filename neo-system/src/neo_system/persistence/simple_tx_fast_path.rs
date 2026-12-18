use super::ExecutionStats;
use hashbrown::{HashMap, HashSet};
use neo_native_contracts::{
    ContractManagement, GasToken, LedgerContract, NativeContract, NeoToken, PolicyContract,
    TemporaryStorage,
};
use neo_primitives::{CallFlags, TriggerType, UInt160, UInt256, Verifiable, WitnessScope};
use neo_protocol::execution::{ApplicationExecuted, Block};
use neo_protocol::{Hardfork, ProtocolSettings};
use neo_smart_contract::application_engine::execution_strategy::{
    ExecutionStrategyObserver, TransferParams, TrivialRetParams, parse_fast_path_candidate,
    parse_trivial_ret_script,
};
use neo_smart_contract::application_engine::{
    EngineNativeServices, FEE_FACTOR, NativeContractsCache, OPCODE_PRICE_MULTIPLIER,
    compute_nep17_transfer_femto, compute_trivial_ret_femto,
};
use neo_smart_contract::contract::Contract;
use neo_storage::persistence::PersistenceDataCache;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{ExecutionEngineLimits, NotifyEventArgs, OpCode, StackItem, VmState};
use parking_lot::Mutex;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
struct AccountEntry {
    balance: i128,
    existed_in_store: bool,
    dirty: bool,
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
    },
}

#[inline]
fn hardfork_activation_height_precomputed(
    config_hardfork_heights: &[Option<u32>; Hardfork::COUNT],
    policy_hardfork_heights: &[Option<u32>; Hardfork::COUNT],
    last_config_managed_height: Option<u32>,
    hardfork: Hardfork,
    index: u32,
) -> Option<u32> {
    let from_policy = !hardfork.is_config_managed()
        || (index > 0 && last_config_managed_height.is_some_and(|activation| index > activation));
    if !from_policy {
        return config_hardfork_heights[usize::from(hardfork.index())];
    }
    policy_hardfork_heights[usize::from(hardfork.index())]
}

#[inline]
fn is_hardfork_enabled_precomputed(
    config_hardfork_heights: &[Option<u32>; Hardfork::COUNT],
    policy_hardfork_heights: &[Option<u32>; Hardfork::COUNT],
    last_config_managed_height: Option<u32>,
    hardfork: Hardfork,
    index: u32,
) -> bool {
    hardfork_activation_height_precomputed(
        config_hardfork_heights,
        policy_hardfork_heights,
        last_config_managed_height,
        hardfork,
        index,
    )
    .is_some_and(|activation| index >= activation)
}

#[inline]
fn femto_to_datoshi_ceil(femto: i128) -> i64 {
    let scale = i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
    let consumed = femto.saturating_add(scale - 1) / scale;
    consumed.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn make_gas_transfer_notification(
    container: Option<&Arc<dyn Verifiable>>,
    gas_hash: UInt160,
    from: Option<&UInt160>,
    to: Option<&UInt160>,
    amount: i128,
) -> Option<NotifyEventArgs> {
    let amount_i64 = i64::try_from(amount).ok()?;
    let from_item = from.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.to_bytes())
    });
    let to_item = to.map_or_else(StackItem::null, |addr| {
        StackItem::from_byte_string(addr.to_bytes())
    });
    Some(NotifyEventArgs::new_with_optional_container(
        container.cloned(),
        gas_hash,
        "Transfer".to_string(),
        vec![from_item, to_item, StackItem::from_i64(amount_i64)],
    ))
}

fn is_gas_transfer_witness_authorized(
    tx: &neo_protocol::payloads::Transaction,
    from: &UInt160,
    gas_hash: &UInt160,
) -> Option<bool> {
    let mut from_signer = None;
    for signer in tx.signers() {
        if signer.scopes().contains(WitnessScope::WITNESS_RULES) {
            return None;
        }
        if from_signer.is_none() && signer.account == *from {
            from_signer = Some(signer);
        }
    }
    let Some(signer) = from_signer else {
        return Some(false);
    };
    let scopes = signer.scopes();
    let authorized = scopes == WitnessScope::GLOBAL
        || scopes.contains(WitnessScope::CALLED_BY_ENTRY)
        || (scopes.contains(WitnessScope::CUSTOM_CONTRACTS)
            && signer.allowed_contracts.contains(gas_hash));
    Some(authorized)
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
            last_hash: block.header.previous_hash,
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
            && block.header.previous_hash == self.last_hash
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
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        let receipts = self.state.apply_block_writes_with_receipts(
            snapshot,
            native_services,
            block,
            block_hash,
            capture_receipts,
            raw_ledger,
            execution_stats,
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
    gas: GasToken,
    neo: NeoToken,
    committee_count: usize,
    committee_script_hashes: Vec<UInt160>,
    validators_script_hashes: Vec<UInt160>,
    committee_reward: i128,
    exec_fee_factor: u32,
    storage_price: u32,
    huyao_enabled: bool,
    temp_storage_empty: bool,
    gas_transfer_cpu_fee: i64,
    gas_transfer_storage_fee: i64,
    ret_only_femto: i128,
    max_instructions: u64,
    accounts: HashMap<UInt160, AccountEntry>,
    dirty_account_addrs: Vec<UInt160>,
    total_supply: i128,
    dirty_total_supply: bool,
    plain_accounts: HashMap<UInt160, bool>,
    voter_rewards: HashMap<StorageKey, i128>,
    dirty_voter_rewards: HashSet<StorageKey>,
    dirty_committee_refresh: Option<(StorageKey, Vec<u8>)>,
    pending_raw_ledger_writes: Vec<(Vec<u8>, Vec<u8>)>,
    seen_tx_hashes: HashSet<UInt256>,
    last_current_block: Option<(UInt256, u32)>,
    scratch_accounts: Vec<(UInt160, AccountEntry)>,
    scratch_account_index: HashMap<UInt160, usize>,
    scratch_actions: Vec<(UInt256, UInt160, i128, ParsedTxAction)>,
    scratch_tx_hashes: Vec<UInt256>,
    scratch_tx_hash_set: HashSet<UInt256>,
    scratch_voter_deltas: Vec<(StorageKey, i128)>,
    scratch_written_accounts: Vec<bool>,
    last_block_parallel_conflicts: u64,
}

impl SimpleTxFastState {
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

        let mut config_hardfork_heights = [None; Hardfork::COUNT];
        for hf in Hardfork::ALL {
            config_hardfork_heights[usize::from(hf.index())] = settings.hardforks.get(&hf).copied();
        }
        let last_config_managed_height =
            config_hardfork_heights[usize::from(Hardfork::LAST_CONFIG_MANAGED.index())];
        let mut policy_hardfork_heights = [None; Hardfork::COUNT];
        for (hardfork, height) in PolicyContract::all_hardfork_heights(snapshot) {
            policy_hardfork_heights[usize::from(hardfork.index())] = Some(height);
        }
        let mut activation_heights = Vec::with_capacity(Hardfork::COUNT);
        for hf in Hardfork::ALL {
            for candidate in [
                config_hardfork_heights[usize::from(hf.index())],
                policy_hardfork_heights[usize::from(hf.index())],
            ]
            .into_iter()
            .flatten()
            {
                if candidate > 0
                    && hardfork_activation_height_precomputed(
                        &config_hardfork_heights,
                        &policy_hardfork_heights,
                        last_config_managed_height,
                        hf,
                        candidate,
                    ) == Some(candidate)
                {
                    activation_heights.push(candidate);
                }
            }
        }
        activation_heights.sort_unstable();
        activation_heights.dedup();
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

        let Some(total_supply) = gas.total_supply_i128_snapshot(snapshot) else {
            return Ok(None);
        };
        if total_supply < 0 {
            return Ok(None);
        }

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
            gas,
            neo,
            committee_count,
            committee_script_hashes,
            validators_script_hashes,
            committee_reward,
            exec_fee_factor,
            storage_price,
            huyao_enabled,
            temp_storage_empty,
            gas_transfer_cpu_fee: method_meta.cpu_fee,
            gas_transfer_storage_fee: method_meta.storage_fee,
            ret_only_femto,
            max_instructions: ExecutionEngineLimits::default().max_instructions,
            accounts: HashMap::with_capacity(64),
            dirty_account_addrs: Vec::with_capacity(64),
            total_supply,
            dirty_total_supply: false,
            plain_accounts: HashMap::with_capacity(64),
            voter_rewards: HashMap::with_capacity(committee_count),
            dirty_voter_rewards: HashSet::with_capacity(committee_count),
            dirty_committee_refresh: None,
            pending_raw_ledger_writes: Vec::with_capacity(256),
            seen_tx_hashes: HashSet::with_capacity(256),
            last_current_block: None,
            scratch_accounts: Vec::with_capacity(32),
            scratch_account_index: HashMap::with_capacity(64),
            scratch_actions: Vec::with_capacity(32),
            scratch_tx_hashes: Vec::with_capacity(32),
            scratch_tx_hash_set: HashSet::with_capacity(32),
            scratch_voter_deltas: Vec::with_capacity(committee_count),
            scratch_written_accounts: Vec::with_capacity(64),
            last_block_parallel_conflicts: 0,
        }))
    }

    #[inline]
    pub(super) fn last_block_parallel_conflicts(&self) -> u64 {
        self.last_block_parallel_conflicts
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
            let (balance, existed_in_store) = self
                .gas
                .balance_with_presence_i128_snapshot(snapshot, account)?;
            if balance < 0 {
                return None;
            }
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
    ) -> Result<bool, String> {
        let block_index = block.index();
        let has_activation = block_index <= self.max_activation_height
            && self.activation_heights.binary_search(&block_index).is_ok();
        if block_index == 0
            || block.transactions.is_empty()
            || block.header.witnesses.len() != 1
            || usize::from(block.header.primary_index) >= self.validators_script_hashes.len()
            || has_activation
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
        let scale = i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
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
            } else if let Some(params) = parse_fast_path_candidate(script) {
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
                let required_femto = compute_nep17_transfer_femto(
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
        let primary_idx = usize::from(block.header.primary_index);
        let Some(&primary_recipient) = self.validators_script_hashes.get(primary_idx) else {
            return Ok(false);
        };
        let net_fee_recipient = (net_fee_i128 > 0).then_some(primary_recipient);
        if let Some(recipient) = net_fee_recipient {
            let Some(entry_idx) = self.read_scratch_account_idx(snapshot, &recipient) else {
                return Ok(false);
            };
            let Some(new_bal) = self.scratch_accounts[entry_idx]
                .1
                .balance
                .checked_add(net_fee_i128)
            else {
                return Ok(false);
            };
            let Some(next_sup) = scratch_supply.checked_add(net_fee_i128) else {
                return Ok(false);
            };
            self.scratch_accounts[entry_idx].1.balance = new_bal;
            self.scratch_accounts[entry_idx].1.dirty = true;
            scratch_supply = next_sup;
        }

        // Simulate Application transactions and track exact speculative dependency conflicts
        // for parallel-execution observability when parallel execution is enabled.
        let mut parallel_conflicts = 0u64;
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
                if from_idx >= self.scratch_written_accounts.len() {
                    self.scratch_written_accounts.resize(from_idx + 1, false);
                }
                let from_balance = self.scratch_accounts[from_idx].1.balance;
                if from_balance < amount {
                    return Ok(false);
                }
                if from == to {
                    if amount > 0 && self.scratch_written_accounts[from_idx] {
                        parallel_conflicts += 1;
                    }
                    if from_balance.checked_add(amount).is_none() {
                        return Ok(false);
                    }
                } else if amount > 0 {
                    let Some(to_idx) = self.read_scratch_account_idx(snapshot, &to) else {
                        return Ok(false);
                    };
                    let needed_len = from_idx.max(to_idx) + 1;
                    if needed_len > self.scratch_written_accounts.len() {
                        self.scratch_written_accounts.resize(needed_len, false);
                    }
                    if self.scratch_written_accounts[from_idx]
                        || self.scratch_written_accounts[to_idx]
                    {
                        parallel_conflicts += 1;
                    }
                    let Some(new_to) = self.scratch_accounts[to_idx].1.balance.checked_add(amount)
                    else {
                        return Ok(false);
                    };
                    self.scratch_accounts[from_idx].1.balance = from_balance - amount;
                    self.scratch_accounts[from_idx].1.dirty = true;
                    self.scratch_accounts[to_idx].1.balance = new_to;
                    self.scratch_accounts[to_idx].1.dirty = true;
                    self.scratch_written_accounts[from_idx] = true;
                    self.scratch_written_accounts[to_idx] = true;
                }
            }
        }
        self.last_block_parallel_conflicts = parallel_conflicts;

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
            let Some(new_bal) = self.scratch_accounts[entry_idx]
                .1
                .balance
                .checked_add(self.committee_reward)
            else {
                return Ok(false);
            };
            let Some(next_sup) = scratch_supply.checked_add(self.committee_reward) else {
                return Ok(false);
            };
            self.scratch_accounts[entry_idx].1.balance = new_bal;
            self.scratch_accounts[entry_idx].1.dirty = true;
            scratch_supply = next_sup;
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
        params: &TransferParams,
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
        let required_instructions = params.entry_instructions.len() as u64 + 3;
        Ok(required_instructions <= self.max_instructions)
    }

    pub(super) fn apply_block_deferred(
        &mut self,
        snapshot: &PersistenceDataCache,
        native_services: &EngineNativeServices,
        block: &Block,
        block_hash: &UInt256,
        execution_stats: &ExecutionStats,
    ) -> Result<bool, String> {
        if !self.prepare_and_simulate_block(snapshot, native_services, block, false, true)? {
            return Ok(false);
        }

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
            .reserve(2 + self.scratch_tx_hashes.len());
        self.pending_raw_ledger_writes
            .push((raw_hash_key, raw_hash_val));
        self.pending_raw_ledger_writes
            .push((raw_block_key, raw_block_val));
        for (tx, &tx_hash) in block.transactions.iter().zip(self.scratch_tx_hashes.iter()) {
            self.pending_raw_ledger_writes.push(
                self.ledger
                    .encode_transaction_raw_entry(tx, &tx_hash, block.index(), tx_vm_state)
                    .map_err(|error| error.to_string())?,
            );
        }
        self.seen_tx_hashes
            .extend(self.scratch_tx_hashes.iter().copied());
        self.last_current_block = Some((*block_hash, block.index()));

        for (_, _, _, action) in &self.scratch_actions {
            if matches!(action, ParsedTxAction::SimpleGasTransfer { .. }) {
                execution_stats.record_direct_transfer_attempt();
            }
        }
        Ok(true)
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
    ) -> Result<Option<Vec<ApplicationExecuted>>, String> {
        if !self.prepare_and_simulate_block(
            snapshot,
            native_services,
            block,
            capture_receipts,
            false,
        )? {
            return Ok(None);
        }

        let tx_vm_state = if self.huyao_enabled {
            VmState::HALT
        } else {
            VmState::NONE
        };

        let mut tracked_writes = Vec::with_capacity(
            4 + self.dirty_account_addrs.len()
                + self.dirty_voter_rewards.len()
                + if raw_ledger {
                    0
                } else {
                    3 + block.transactions.len()
                },
        );
        let mut raw_writes = if raw_ledger {
            Vec::with_capacity(2 + block.transactions.len())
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
        }
        tracked_writes.push(
            self.ledger
                .encode_current_block_entry(block_hash, block.index())
                .map_err(|error| error.to_string())?,
        );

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
        if let Some((block_hash, index)) = self.last_current_block.take() {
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
                    .stage_commit_only_raw_writes(raw_ledger)
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        } else {
            for (raw_key, raw_val) in raw_ledger {
                tracked_writes.push((
                    StorageKey::from_bytes(&raw_key),
                    StorageItem::from_bytes(raw_val),
                ));
            }
            if !tracked_writes.is_empty() {
                snapshot
                    .try_update_batch_uncached(tracked_writes)
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        }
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
                } else {
                    tracked_writes.push(GasToken::encode_account_entry_i128(&addr, entry.balance));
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
            tracked_writes.push(GasToken::encode_total_supply_entry_i128(self.total_supply));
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
            let primary_idx = usize::from(block.header.primary_index);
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
            let (gas_consumed, notifications) = match &self.scratch_actions[idx].3 {
                ParsedTxAction::TrivialRet { required_femto } => {
                    (femto_to_datoshi_ceil(*required_femto), Vec::new())
                }
                ParsedTxAction::SimpleGasTransfer {
                    from,
                    to,
                    amount,
                    required_femto,
                } => {
                    let tx_container: Arc<dyn Verifiable> = Arc::new(tx.clone());
                    let notifications = make_gas_transfer_notification(
                        Some(&tx_container),
                        self.gas_hash,
                        Some(from),
                        Some(to),
                        *amount,
                    )
                    .into_iter()
                    .collect();
                    (femto_to_datoshi_ceil(*required_femto), notifications)
                }
            };
            receipts.push(ApplicationExecuted::new(
                Some(tx.clone()),
                TriggerType::Application,
                VmState::HALT,
                None,
                gas_consumed,
                Vec::new(),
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
