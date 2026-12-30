//! Hybrid-block transaction-level native fast-op (`v0.27` Phase 1A).
//!
//! Unlike `SimpleTxFastState` (which requires 100% of transactions in a block to
//! be simple GAS transfers or trivial `RET`), this module runs per-transaction
//! inside both `execute_serially` and `BlockStmTransactionLoop` whenever
//! `ExecutionMode::Auto` is active, bypassing `ApplicationEngine` construction
//! and child-overlay cloning for every eligible transaction even in mixed blocks
//! that also execute arbitrary smart contracts.
//!
//! # Zero-divergence invariants (Neo C# `v3.11.3`)
//! - Never mutates `snapshot` unless EVERY eligibility, witness, hardfork, fee,
//!   whitelist, blocked-account, non-contract-recipient, and balance check passes.
//! - Any ineligible, faulting, whitelisted, contract-target, policy-mutated, or
//!   non-canonical transaction returns `Ok(None)` before writing a single byte so
//!   canonical `ApplicationEngine` executes it identically to C# `v3.11.3`.
//! - When `rw_set` is supplied (speculative parallel execution), every storage
//!   dependency read or written (Policy fees/hardforks/blocks/whitelist,
//!   ContractManagement recipient presence, and GasToken account balances) is
//!   recorded under exact canonical `RwKey`s so conflict detection is 100% exact.

use super::fast_path_kernel::{
    HardforkTables, compute_plain_gas_transfer_balances, is_gas_transfer_witness_authorized,
    make_gas_transfer_notification,
};
use super::*;
use neo_execution::application_engine::execution_strategy::{
    TrivialRetParams, parse_relaxed_fast_path_candidate, parse_trivial_ret_script,
};
use neo_execution::application_engine::{
    FEMTO_PER_DATOSHI, NATIVE_METHOD_ENTRY_INSTRUCTIONS, compute_relaxed_nep17_transfer_femto,
    compute_trivial_ret_femto, femto_to_datoshi_ceil,
};
use neo_execution::native::contract_management::PREFIX_CONTRACT;
use neo_execution::native::fungible_token::PREFIX_ACCOUNT as GAS_ACCOUNT_PREFIX;
use neo_execution::{ContractManagement, GasToken, NativeContract, PolicyContract};
use neo_protocol::Hardfork;
use neo_protocol::payloads::Transaction;
use neo_storage::{StorageItem, StorageKey};
use neo_vm::{ExecutionEngineLimits, NotifyEventArgs, RwKey, RwSetTracker};

const CONTRACT_MANAGEMENT_ID: i32 = ContractManagement::ID;
const GAS_TOKEN_ID: i32 = GasToken::ID;
const POLICY_CONTRACT_ID: i32 = PolicyContract::ID;

const PREFIX_BLOCKED_ACCOUNT: u8 = PolicyContract::PREFIX_BLOCKED_ACCOUNT;
const PREFIX_WHITELISTED_FEE_CONTRACTS: u8 = PolicyContract::PREFIX_WHITELISTED_FEE_CONTRACTS;
const PREFIX_EXEC_FEE_FACTOR: u8 = PolicyContract::PREFIX_EXEC_FEE_FACTOR;
const PREFIX_STORAGE_PRICE: u8 = PolicyContract::PREFIX_STORAGE_PRICE;
const PREFIX_HARDFORK: u8 = PolicyContract::PREFIX_HARDFORK;

/// Per-block immutable pricing/hardfork metadata shared across all eligible
/// transactions in the same persisting block (initialized once per block).
pub(super) struct HybridBlockFastContext {
    gas_hash: UInt160,
    exec_fee_factor: i64,
    storage_price: u32,
    policy_huyao: bool,
    configured_huyao: bool,
    faun_enabled: bool,
    gas_unblocked_and_not_whitelisted: bool,
    gas_transfer_cpu_fee: i64,
    gas_transfer_storage_fee: i64,
    max_instructions: u64,
}

#[inline]
fn record_policy_init_rw(rw_set: &mut RwSetTracker) {
    rw_set.record_read(RwKey::from_contract_and_suffix(
        POLICY_CONTRACT_ID,
        &[PREFIX_EXEC_FEE_FACTOR],
    ));
    rw_set.record_read(RwKey::from_contract_and_suffix(
        POLICY_CONTRACT_ID,
        &[PREFIX_STORAGE_PRICE],
    ));
    rw_set.record_read_prefix(RwKey::from_contract_and_suffix(
        POLICY_CONTRACT_ID,
        &[PREFIX_HARDFORK],
    ));
}

#[inline]
fn record_key_read(rw_set: &mut RwSetTracker, contract_id: i32, prefix: u8, hash: &UInt160) {
    let mut suffix = [0u8; 1 + neo_primitives::UINT160_SIZE];
    suffix[0] = prefix;
    suffix[1..].copy_from_slice(&hash.as_bytes());
    rw_set.record_read(RwKey::from_contract_and_suffix(contract_id, &suffix));
}

#[inline]
fn record_key_write(rw_set: &mut RwSetTracker, contract_id: i32, prefix: u8, hash: &UInt160) {
    let mut suffix = [0u8; 1 + neo_primitives::UINT160_SIZE];
    suffix[0] = prefix;
    suffix[1..].copy_from_slice(&hash.as_bytes());
    rw_set.record_write(RwKey::from_contract_and_suffix(contract_id, &suffix));
}

impl HybridBlockFastContext {
    pub(super) fn try_init(
        settings: &neo_protocol::ProtocolSettings,
        snapshot: &PersistenceDataCache,
        block_index: u32,
        cache: &NativeCacheHandle,
    ) -> Option<Self> {
        if block_index == 0
            || GasToken::has_watched_account()
            || snapshot.has_pending_contract_writes(POLICY_CONTRACT_ID)
        {
            return None;
        }
        let tables = HardforkTables::load(settings, snapshot);
        let policy = PolicyContract::new();
        let is_active = |hf: Hardfork, h: u32| tables.is_active(hf, h);

        // C# uses ProtocolSettings for dynamic pricing, fee scaling and
        // transaction VM state persistence. Runtime native calls query Policy.
        let faun_fee_scaling = settings.is_hardfork_enabled(Hardfork::HfFaun, block_index);
        let configured_huyao = settings.is_hardfork_enabled(Hardfork::HfHuyao, block_index);
        let faun_enabled = is_active(Hardfork::HfFaun, block_index);
        let policy_huyao = is_active(Hardfork::HfHuyao, block_index);
        let (exec_fee_factor, storage_price) =
            policy.get_fee_settings_snapshot(snapshot, faun_fee_scaling)?;

        let gas = GasToken::new();
        let gas_hash = gas.hash();
        if !gas.is_active_with(&is_active, block_index) {
            return None;
        }

        let method_meta = {
            let mut guard = cache.lock();
            guard
                .get_or_build(&gas)
                .get_method_shared_with("transfer", 4, is_active, block_index)
                .ok()
                .flatten()?
        };
        let required_flags = CallFlags::from_bits(method_meta.required_call_flags)?;
        if !CallFlags::ALL.contains(required_flags)
            || method_meta.cpu_fee < 0
            || method_meta.storage_fee < 0
        {
            return None;
        }

        let raw_limit = ExecutionEngineLimits::default().max_instructions;
        let max_instructions = if raw_limit == 0 { u64::MAX } else { raw_limit };
        let gas_unblocked = matches!(policy.is_blocked_snapshot(snapshot, &gas_hash), Ok(false));
        let gas_not_whitelisted =
            !faun_enabled || !policy.is_contract_whitelisted_any_snapshot(snapshot, &gas_hash);

        Some(Self {
            gas_hash,
            exec_fee_factor,
            storage_price,
            policy_huyao,
            configured_huyao,
            faun_enabled,
            gas_unblocked_and_not_whitelisted: gas_unblocked && gas_not_whitelisted,
            gas_transfer_cpu_fee: method_meta.cpu_fee,
            gas_transfer_storage_fee: method_meta.storage_fee,
            max_instructions,
        })
    }
}

#[inline]
fn is_plain_account(
    snapshot: &PersistenceDataCache,
    native_services: &EngineNativeServices,
    cache: &NativeCacheHandle,
    account: &UInt160,
    cache_view: Option<(usize, u64)>,
) -> bool {
    if native_services.registry.get(account).is_some() {
        return false;
    }
    if let Some(view) = cache_view {
        let cached = cache
            .lock()
            .for_view(view)
            .contract_presence_cached(account);
        if let Some(exists) = cached {
            return !exists;
        }
    }
    let key = StorageKey::create_with_uint160(CONTRACT_MANAGEMENT_ID, PREFIX_CONTRACT, account);
    let exists = snapshot.with_value_bytes(&key, |_| ()).is_some();
    if let Some(view) = cache_view {
        cache
            .lock()
            .for_view(view)
            .cache_contract_presence(*account, exists);
    }
    !exists
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_execute_direct_fast_op(
    factory: &engine_port::SystemEngineFactory,
    tx: &Transaction,
    tx_hash: &UInt256,
    container: &Arc<dyn Verifiable>,
    snapshot: &Arc<PersistenceDataCache>,
    block: &Arc<Block>,
    cache: &NativeCacheHandle,
    detailed: bool,
    defer_publish: bool,
    mut rw_set: Option<&mut RwSetTracker>,
) -> Result<Option<DirectFastOpOutcome>, LedgerError> {
    if factory.execution_mode != ExecutionMode::Auto
        || factory.stats.profiling_enabled.load(Ordering::Relaxed)
        || factory.state_reads_collector.is_some()
        || tx.system_fee() < 0
    {
        return Ok(None);
    }

    // Fast pre-parse before touching block context or snapshot locks: decline
    // immediately for arbitrary smart contract scripts (~5 ns check).
    let script = tx.script();
    let trivial_ret: Option<TrivialRetParams> = parse_trivial_ret_script(script);
    let transfer_params = if trivial_ret.is_none() {
        parse_relaxed_fast_path_candidate(script)
    } else {
        None
    };
    if trivial_ret.is_none() && transfer_params.is_none() {
        return Ok(None);
    }

    // If any earlier transaction in this block (or batch) mutated PolicyContract,
    // decline to canonical execution so mutated fees/blocks/hardforks apply live.
    if snapshot.has_pending_contract_writes(POLICY_CONTRACT_ID) {
        return Ok(None);
    }

    let Some(ctx) = factory
        .hybrid_fast_ctx
        .get_or_init(|| {
            HybridBlockFastContext::try_init(
                &factory.settings,
                snapshot.as_ref(),
                block.index(),
                cache,
            )
        })
        .as_ref()
    else {
        return Ok(None);
    };

    let scale = FEMTO_PER_DATOSHI;
    let fee_amount = i128::from(tx.system_fee()).saturating_mul(scale);

    // Case 1: Trivial `[]` / `RET` / `NOP* [RET]` script.
    if let Some(params) = trivial_ret {
        let required_instructions = u64::from(params.nop_count) + u64::from(params.has_ret);
        if required_instructions > ctx.max_instructions {
            return Ok(None);
        }
        let total_femto =
            compute_trivial_ret_femto(params, ctx.exec_fee_factor, ctx.configured_huyao);
        if fee_amount < total_femto {
            return Ok(None);
        }
        let gas_consumed = femto_to_datoshi_ceil(total_femto);
        if let Some(tracker) = rw_set.as_deref_mut() {
            record_policy_init_rw(tracker);
            tracker.set_gas_used(gas_consumed);
        }
        factory.stats.record_strategy_outcome(
            ExecutionStrategy::DirectTransfer,
            VmState::HALT,
            None,
        );

        let receipt = ExecutionReceipt {
            trigger: TriggerType::Application,
            transaction_hash: Some(*tx_hash),
            vm_state: VmState::HALT,
            gas_consumed,
            exception: None,
        };
        let pending_publish = emit_or_defer_executed(
            &factory.recorder,
            detailed,
            defer_publish,
            tx,
            gas_consumed,
            Vec::new(),
            Vec::new(),
        );
        return Ok(Some(DirectFastOpOutcome {
            vm_state: VmState::HALT,
            huyao_enabled: ctx.configured_huyao,
            receipt,
            pending_publish,
        }));
    }

    // Case 2: Relaxed single-call `GasToken.transfer(from, to, amount, data)` template
    // (accepts `PUSHNULL`/`PUSHM1`/`PUSH0..=PUSH16`/empty `PUSHDATA1` data and
    // `{[], [RET], [ASSERT], [ASSERT, RET]}` tails; `CallFlags::ALL`).
    let params = transfer_params.expect("transfer params checked above");
    let Ok(contract_hash) = UInt160::from_bytes(params.contract_hash_bytes()) else {
        return Ok(None);
    };
    if contract_hash != ctx.gas_hash {
        return Ok(None);
    }
    let Some(amount) = params.amount_i128().filter(|&v| v >= 0) else {
        return Ok(None);
    };
    let Ok(amount_i64) = i64::try_from(amount) else {
        return Ok(None);
    };
    let Ok(from) = UInt160::from_bytes(params.from_bytes()) else {
        return Ok(None);
    };
    let Ok(to) = UInt160::from_bytes(params.to_bytes()) else {
        return Ok(None);
    };

    if !matches!(
        is_gas_transfer_witness_authorized(tx, &from, &ctx.gas_hash),
        Some(true)
    ) {
        return Ok(None);
    }

    let required_instructions =
        params.entry_instruction_count as u64 + NATIVE_METHOD_ENTRY_INSTRUCTIONS;
    if required_instructions > ctx.max_instructions {
        return Ok(None);
    }
    let Some(total_femto) = compute_relaxed_nep17_transfer_femto(
        &params,
        ctx.gas_transfer_cpu_fee,
        ctx.gas_transfer_storage_fee,
        ctx.exec_fee_factor,
        ctx.storage_price,
        ctx.policy_huyao,
        ctx.configured_huyao,
    ) else {
        return Ok(None);
    };
    if fee_amount < total_femto {
        return Ok(None);
    }

    if !ctx.gas_unblocked_and_not_whitelisted {
        return Ok(None);
    }

    let cache_view = snapshot.pinned_view_for_contract(CONTRACT_MANAGEMENT_ID);

    // Both participants must be plain accounts (matching `direct_nep17.rs`);
    // contract recipients must fall back so canonical VM invokes `onNEP17Payment`.
    if !is_plain_account(
        snapshot.as_ref(),
        &factory.native_services,
        cache,
        &from,
        cache_view,
    ) || (to != from
        && !is_plain_account(
            snapshot.as_ref(),
            &factory.native_services,
            cache,
            &to,
            cache_view,
        ))
    {
        return Ok(None);
    }

    // Validate balances BEFORE performing any storage mutation so any failure
    // declines cleanly without dirtying `snapshot`.
    if amount > 0 {
        let from_key = StorageKey::create_with_uint160(GAS_TOKEN_ID, GAS_ACCOUNT_PREFIX, &from);
        let Some(Some(from_balance)) =
            snapshot.with_value_bytes(&from_key, GasToken::decode_account_balance_i128_fast)
        else {
            return Ok(None);
        };
        if from_balance < amount {
            return Ok(None);
        }

        if from == to {
            if compute_plain_gas_transfer_balances(&from, &to, from_balance, from_balance, amount)
                .is_none()
            {
                return Ok(None);
            }
            if let Some(tracker) = rw_set.as_deref_mut() {
                record_key_read(tracker, GAS_TOKEN_ID, GAS_ACCOUNT_PREFIX, &from);
            }
        } else {
            let to_key = StorageKey::create_with_uint160(GAS_TOKEN_ID, GAS_ACCOUNT_PREFIX, &to);
            let (to_existed, to_balance) = match snapshot
                .with_value_bytes(&to_key, GasToken::decode_account_balance_i128_fast)
            {
                Some(Some(val)) if val >= 0 => (true, val),
                Some(_) => return Ok(None),
                None => (false, 0i128),
            };
            let Some((new_from, Some(new_to))) =
                compute_plain_gas_transfer_balances(&from, &to, from_balance, to_balance, amount)
            else {
                return Ok(None);
            };

            let (to_buf, to_len) = GasToken::encode_account_state_i128_fast(new_to);
            let to_item = StorageItem::from_slice(&to_buf[..to_len]);
            if new_from == 0 {
                snapshot.delete(&from_key);
                if to_existed {
                    snapshot.update(to_key, to_item);
                } else {
                    snapshot.add(to_key, to_item);
                }
            } else {
                let (from_buf, from_len) = GasToken::encode_account_state_i128_fast(new_from);
                snapshot
                    .try_stage_array_with_hints([
                        (
                            from_key,
                            StorageItem::from_slice(&from_buf[..from_len]),
                            true,
                        ),
                        (to_key, to_item, to_existed),
                    ])
                    .map_err(|error| LedgerError::Engine {
                        message: error.to_string(),
                    })?;
            }

            if let Some(tracker) = rw_set.as_deref_mut() {
                record_key_read(tracker, GAS_TOKEN_ID, GAS_ACCOUNT_PREFIX, &from);
                record_key_read(tracker, GAS_TOKEN_ID, GAS_ACCOUNT_PREFIX, &to);
                record_key_write(tracker, GAS_TOKEN_ID, GAS_ACCOUNT_PREFIX, &from);
                record_key_write(tracker, GAS_TOKEN_ID, GAS_ACCOUNT_PREFIX, &to);
            }
        }
    }

    let gas_consumed = femto_to_datoshi_ceil(total_femto);
    if let Some(tracker) = rw_set {
        record_policy_init_rw(tracker);
        record_key_read(
            tracker,
            POLICY_CONTRACT_ID,
            PREFIX_BLOCKED_ACCOUNT,
            &ctx.gas_hash,
        );
        if ctx.faun_enabled {
            let mut wl_prefix = [0u8; 1 + neo_primitives::UINT160_SIZE];
            wl_prefix[0] = PREFIX_WHITELISTED_FEE_CONTRACTS;
            wl_prefix[1..].copy_from_slice(&ctx.gas_hash.as_bytes());
            tracker.record_read_prefix(RwKey::from_contract_and_suffix(
                POLICY_CONTRACT_ID,
                &wl_prefix,
            ));
            record_key_read(
                tracker,
                CONTRACT_MANAGEMENT_ID,
                PREFIX_CONTRACT,
                &ctx.gas_hash,
            );
        }
        record_key_read(tracker, CONTRACT_MANAGEMENT_ID, PREFIX_CONTRACT, &from);
        if to != from {
            record_key_read(tracker, CONTRACT_MANAGEMENT_ID, PREFIX_CONTRACT, &to);
        }
        tracker.set_gas_used(gas_consumed);
    }

    factory.stats.record_direct_transfer_attempt();
    factory
        .stats
        .record_strategy_outcome(ExecutionStrategy::DirectTransfer, VmState::HALT, None);

    let receipt = ExecutionReceipt {
        trigger: TriggerType::Application,
        transaction_hash: Some(*tx_hash),
        vm_state: VmState::HALT,
        gas_consumed,
        exception: None,
    };

    let materialize = detailed && factory.recorder.should_materialize_executed();
    let notifications = if materialize {
        make_gas_transfer_notification(
            Some(container),
            ctx.gas_hash,
            Some(&from),
            Some(&to),
            i128::from(amount_i64),
        )
        .into_iter()
        .collect()
    } else {
        Vec::new()
    };
    let result_stack = if materialize && !params.tail.has_assert() {
        vec![neo_vm::StackItem::from_bool(true)]
    } else {
        Vec::new()
    };
    let pending_publish = emit_or_defer_executed(
        &factory.recorder,
        detailed,
        defer_publish,
        tx,
        gas_consumed,
        result_stack,
        notifications,
    );

    Ok(Some(DirectFastOpOutcome {
        vm_state: VmState::HALT,
        huyao_enabled: ctx.configured_huyao,
        receipt,
        pending_publish,
    }))
}

fn emit_or_defer_executed(
    recorder: &Arc<ExecutionRecorder>,
    detailed: bool,
    defer_publish: bool,
    tx: &Transaction,
    gas_consumed: i64,
    result_stack: Vec<neo_vm::StackItem>,
    notifications: Vec<NotifyEventArgs>,
) -> Option<Box<dyn FnOnce() + Send>> {
    if !detailed || !recorder.should_materialize_executed() {
        return None;
    }
    let executed = ApplicationExecuted::new(
        Some(Arc::new(tx.clone())),
        TriggerType::Application,
        VmState::HALT,
        None,
        gas_consumed,
        result_stack,
        notifications,
        Vec::new(),
    );
    if defer_publish {
        let rec = Arc::clone(recorder);
        Some(Box::new(move || rec.publish(executed)))
    } else {
        recorder.publish(executed);
        None
    }
}
