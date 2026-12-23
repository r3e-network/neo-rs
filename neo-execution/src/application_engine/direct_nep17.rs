//! Direct dispatch for strictly parsed native NEP-17 transfers.
//!
//! The entry stack-building instructions are not interpreted, but their fees
//! are charged in order. Native ABI entry, argument serialization, native
//! return conversion, context unload, ASSERT, and snapshot commit reuse the
//! canonical handlers so direct dispatch does not become a second state model.
//!
//! Instruction accounting is the one resource dimension the interpreter loop
//! would otherwise own exclusively. Because the entry stack is never
//! materialized here, every step below charges the same `max_instructions`
//! budget and the same counter `ExecutionEngine::execute_next_internal` charges.

use super::*;
use crate::error::CoreResult;
use neo_primitives::WitnessScope;
use neo_vm::jump_table::control;
use neo_vm::run_stats::RunStats;

const SYSTEM_CONTRACT_CALL_PRICE: i64 = 1 << 15;
/// Instructions the canonical engine executes for a native ABI method entry:
/// `PUSH0`, `System.Contract.CallNative`, `RET`. See `build_native_contract_state`.
pub const NATIVE_METHOD_ENTRY_INSTRUCTIONS: u64 = 3;
/// The NEP-17 template packs exactly four arguments (`from`, `to`, `amount`,
/// `data`); the parser rejects every other item count, so the canonical `PACK`
/// price can be reproduced from this constant.
const TEMPLATE_PACKED_ITEMS: i32 = 4;

/// The first engine-side eligibility gate that declined one parsed transfer.
///
/// The gates run in the order defined by `direct_transfer_decline_reason`, and
/// every reason is a deliberate canonical fallback rather than an error: the
/// canonical VM stays responsible for the outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DirectTransferDeclineReason {
    /// The engine or invocation state cannot host a direct dispatch.
    EngineState,
    /// The target is not an active `NeoToken`/`GasToken` native contract.
    NativeUnavailable,
    /// A participant is a contract, or the snapshot could not prove it is a
    /// plain account.
    ParticipantKind,
    /// A Faun fixed-fee whitelisting conflicts with direct dispatch.
    FixedFeeWhitelist,
    /// The remaining instruction budget cannot cover the entry template.
    InstructionBudget,
}

/// Pricing inputs that determine the successful femtoGAS total for the parsed
/// NEP-17 entry template. Any mismatch recomputes rather than reusing a stale
/// total.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DirectTransferFeeCacheKey {
    native_id: i32,
    contract_hash: UInt160,
    entry_opcodes: [u8; fast_path::nep17_parser::MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT],
    entry_len: u8,
    hardfork_mask: u32,
    exec_fee_factor: u32,
    storage_price: u32,
    call_flags: u8,
    use_dynamic_pricing: bool,
}

/// Exact last successful fee total keyed by every mutable pricing input.
pub(super) struct DirectTransferFeeCache {
    key: DirectTransferFeeCacheKey,
    total_femto: i128,
}

/// Pre-validated inputs for deferred direct NEP-17 transfer dispatch, avoiding
/// duplicate native lookups, participant checks, and femtoGAS calculations.
pub(crate) struct PreparedDirectTransfer {
    contract_hash: UInt160,
    sender: UInt160,
    recipient: UInt160,
    native: Arc<dyn NativeContract>,
    required_instructions: u64,
    total_femto: i128,
    entry_witness_authorized: bool,
    zero_vm_contract_unblocked: bool,
    zero_vm_amount: Option<i128>,
}

impl ApplicationEngine {
    /// Returns whether direct native dispatch is applicable without changing
    /// storage or execution state. Any uncertainty selects the canonical VM.
    pub fn can_execute_direct_nep17_transfer(&mut self, params: &TransferParams) -> bool {
        self.direct_transfer_decline_reason(params).is_none()
    }

    /// Returns the first engine-side eligibility check that declines `params`,
    /// or `None` when direct native dispatch may run. Any uncertainty selects
    /// the canonical VM, so the decline reasons are informational only.
    pub fn direct_transfer_decline_reason(
        &mut self,
        params: &TransferParams,
    ) -> Option<DirectTransferDeclineReason> {
        self.direct_transfer_decline_reason_with_mode(params, false)
    }

    /// Returns the first engine-side eligibility check that declines `params`
    /// when the entry script has not yet been loaded into the VM, or `None`
    /// when deferred direct native dispatch may run.
    pub fn direct_transfer_decline_reason_deferred(
        &mut self,
        params: &TransferParams,
    ) -> Option<DirectTransferDeclineReason> {
        self.prepare_direct_transfer_deferred(params).err()
    }

    /// Pre-validated inputs for deferred direct NEP-17 transfer dispatch.
    pub(crate) fn prepare_direct_transfer_deferred(
        &mut self,
        params: &TransferParams,
    ) -> std::result::Result<PreparedDirectTransfer, DirectTransferDeclineReason> {
        self.direct_transfer_validate_inner(params, true)
    }

    /// Returns the first engine-side eligibility check that declines relaxed `params`.
    pub fn direct_relaxed_transfer_decline_reason_deferred(
        &mut self,
        params: &RelaxedTransferParams,
    ) -> Option<DirectTransferDeclineReason> {
        self.prepare_direct_relaxed_transfer_deferred(params).err()
    }

    /// Validates deferred direct relaxed NEP-17 dispatch once and returns precomputed inputs.
    pub(crate) fn prepare_direct_relaxed_transfer_deferred(
        &mut self,
        params: &RelaxedTransferParams,
    ) -> std::result::Result<PreparedDirectTransfer, DirectTransferDeclineReason> {
        self.direct_relaxed_transfer_validate_inner(params)
    }

    fn direct_relaxed_transfer_validate_inner(
        &mut self,
        params: &RelaxedTransferParams,
    ) -> std::result::Result<PreparedDirectTransfer, DirectTransferDeclineReason> {
        if self.state() != VMState::BREAK {
            return Err(DirectTransferDeclineReason::EngineState);
        }
        let (Ok(contract_hash), Ok(sender), Ok(recipient)) = (
            UInt160::from_bytes(params.contract_hash_bytes()),
            UInt160::from_bytes(params.from_bytes()),
            UInt160::from_bytes(params.to_bytes()),
        ) else {
            return Err(DirectTransferDeclineReason::EngineState);
        };
        if !self.vm_engine.engine().invocation_stack().is_empty() {
            return Err(DirectTransferDeclineReason::EngineState);
        }
        let mut entry_witness_authorized = false;
        if let Some(container) = self.script_container.as_ref() {
            let Some(tx) = container.as_any().downcast_ref::<Transaction>() else {
                return Err(DirectTransferDeclineReason::EngineState);
            };
            if tx
                .attributes()
                .iter()
                .any(|attr| matches!(attr, TransactionAttribute::OracleResponse(_)))
            {
                return Err(DirectTransferDeclineReason::EngineState);
            }
            let mut sender_signer = None;
            for signer in tx.signers() {
                if signer.scopes().contains(WitnessScope::WITNESS_RULES) {
                    return Err(DirectTransferDeclineReason::EngineState);
                }
                if sender_signer.is_none() && signer.account == sender {
                    sender_signer = Some(signer);
                }
            }
            if let Some(signer) = sender_signer {
                let scopes = signer.scopes();
                entry_witness_authorized = scopes == WitnessScope::GLOBAL
                    || scopes.contains(WitnessScope::CALLED_BY_ENTRY)
                    || (scopes.contains(WitnessScope::CUSTOM_CONTRACTS)
                        && signer.allowed_contracts.contains(&contract_hash));
            }
        }
        let block_height = self.persisting_index();
        let Some(native) = self.native_registry.get(&contract_hash) else {
            return Err(DirectTransferDeclineReason::NativeUnavailable);
        };
        if !matches!(native.name(), "NeoToken" | "GasToken")
            || !native.is_active_with(&|hf, h| self.is_hardfork_enabled_at(hf, h), block_height)
        {
            return Err(DirectTransferDeclineReason::NativeUnavailable);
        }
        let is_neo_token = native.name() == "NeoToken";
        let is_gas_token = native.name() == "GasToken";
        let faun_enabled = self.is_hardfork_enabled(Hardfork::HfFaun);
        let huyao_enabled = self.is_hardfork_enabled(Hardfork::HfHuyao);
        let zero_vm_amount = params.amount_i128().filter(|&amount| amount >= 0);
        let notif_headroom = if is_neo_token { 3 } else { 1 };
        let zero_vm_ready = (is_gas_token || is_neo_token)
            && !crate::GasToken::has_watched_account()
            && self.profiler.is_none()
            && self.diagnostic.is_none()
            && !self.whitelisted
            && self.notifications().len().saturating_add(notif_headroom) <= MAX_NOTIFICATION_COUNT
            && zero_vm_amount.is_some();

        let (
            parts,
            cached_whitelist,
            cached_contract_unblocked,
            cached_sender_blocked,
            cached_recipient_blocked,
        ) = self.probe_direct_transfer_eligibility_caches(
            &contract_hash,
            &sender,
            &recipient,
            faun_enabled,
            is_neo_token && huyao_enabled,
            zero_vm_ready,
        );
        if !matches!(parts, Ok(true)) {
            return Err(DirectTransferDeclineReason::ParticipantKind);
        }
        if is_neo_token && huyao_enabled {
            for (participant, cached) in [
                (&sender, cached_sender_blocked),
                (&recipient, cached_recipient_blocked),
            ] {
                let blocked = match cached {
                    Some(b) => {
                        self.record_rw_blocked_account_read(participant, b);
                        Ok(b)
                    }
                    None => self.is_account_blocked_cached(participant),
                };
                if !matches!(blocked, Ok(false)) {
                    return Err(DirectTransferDeclineReason::ParticipantKind);
                }
            }
        }
        if faun_enabled {
            let fee_decision = match cached_whitelist {
                Some(decision) => {
                    self.record_rw_whitelist_read(&contract_hash);
                    Ok(decision)
                }
                None => self.whitelisted_native_fee(contract_hash, "transfer", 4),
            };
            if !matches!(fee_decision, Ok(None)) {
                return Err(DirectTransferDeclineReason::FixedFeeWhitelist);
            }
        }
        let required_instructions =
            params.entry_instruction_count as u64 + NATIVE_METHOD_ENTRY_INSTRUCTIONS;
        if self.direct_transfer_instruction_budget() < required_instructions {
            return Err(DirectTransferDeclineReason::InstructionBudget);
        }
        let Some(total) =
            self.zero_vm_relaxed_gas_transfer_total_femto(params, contract_hash, &native)
        else {
            return Err(DirectTransferDeclineReason::EngineState);
        };
        if self.fee_amount.saturating_sub(self.fee_consumed) < total {
            return Err(DirectTransferDeclineReason::EngineState);
        }
        let zero_vm_contract_unblocked = if zero_vm_ready {
            match cached_contract_unblocked {
                Some(blocked) => {
                    self.record_rw_blocked_account_read(&contract_hash, blocked);
                    !blocked
                }
                None => matches!(self.is_account_blocked_cached(&contract_hash), Ok(false)),
            }
        } else {
            false
        };
        Ok(PreparedDirectTransfer {
            contract_hash,
            sender,
            recipient,
            native,
            required_instructions,
            total_femto: total,
            entry_witness_authorized,
            zero_vm_contract_unblocked,
            zero_vm_amount,
        })
    }

    fn direct_transfer_decline_reason_with_mode(
        &mut self,
        params: &TransferParams,
        deferred_entry: bool,
    ) -> Option<DirectTransferDeclineReason> {
        self.direct_transfer_validate_inner(params, deferred_entry)
            .err()
    }

    fn direct_transfer_validate_inner(
        &mut self,
        params: &TransferParams,
        deferred_entry: bool,
    ) -> std::result::Result<PreparedDirectTransfer, DirectTransferDeclineReason> {
        if self.state() != VMState::BREAK {
            return Err(DirectTransferDeclineReason::EngineState);
        }
        let (Ok(contract_hash), Ok(sender), Ok(recipient)) = (
            UInt160::from_bytes(params.contract_hash_bytes()),
            UInt160::from_bytes(params.from_bytes()),
            UInt160::from_bytes(params.to_bytes()),
        ) else {
            // The strict parser only emits 20-byte identities; malformed
            // identities mean the engine state is unusable, so stay canonical.
            return Err(DirectTransferDeclineReason::EngineState);
        };
        let mut entry_witness_authorized = false;
        if deferred_entry {
            if !self.vm_engine.engine().invocation_stack().is_empty() {
                return Err(DirectTransferDeclineReason::EngineState);
            }
            if let Some(container) = self.script_container.as_ref() {
                let Some(tx) = container.as_any().downcast_ref::<Transaction>() else {
                    return Err(DirectTransferDeclineReason::EngineState);
                };
                // `OracleResponse` swaps signers from storage; `WITNESS_RULES`
                // may inspect the entry/calling script hash (`CalledByContract`).
                if tx
                    .attributes()
                    .iter()
                    .any(|attr| matches!(attr, TransactionAttribute::OracleResponse(_)))
                {
                    return Err(DirectTransferDeclineReason::EngineState);
                }
                // Fuse the entry-witness lookup with the signer scope scan so
                // the prepared zero-VM path does not rescan the transaction.
                let mut sender_signer = None;
                for signer in tx.signers() {
                    if signer.scopes().contains(WitnessScope::WITNESS_RULES) {
                        return Err(DirectTransferDeclineReason::EngineState);
                    }
                    if sender_signer.is_none() && signer.account == sender {
                        sender_signer = Some(signer);
                    }
                }
                if let Some(signer) = sender_signer {
                    let scopes = signer.scopes();
                    entry_witness_authorized = scopes == WitnessScope::GLOBAL
                        || scopes.contains(WitnessScope::CALLED_BY_ENTRY)
                        || (scopes.contains(WitnessScope::CUSTOM_CONTRACTS)
                            && signer.allowed_contracts.contains(&contract_hash));
                }
            }
        } else {
            if self.vm_engine.engine().invocation_stack().len() != 1 {
                return Err(DirectTransferDeclineReason::EngineState);
            }
            if !self
                .get_current_call_flags()
                .is_ok_and(|flags| flags.contains(CallFlags::READ_STATES | CallFlags::ALLOW_CALL))
            {
                return Err(DirectTransferDeclineReason::EngineState);
            }
        }
        let block_height = self.persisting_index();
        let Some(native) = self.native_registry.get(&contract_hash) else {
            return Err(DirectTransferDeclineReason::NativeUnavailable);
        };
        if !matches!(native.name(), "NeoToken" | "GasToken")
            || !native.is_active_with(&|hf, h| self.is_hardfork_enabled_at(hf, h), block_height)
        {
            return Err(DirectTransferDeclineReason::NativeUnavailable);
        }
        // Both transfer participants must be plain accounts. A contract
        // recipient can queue onNEP17Payment, and a contract sender can be
        // re-entered by the GAS reward callbacks the native method triggers
        // (`GasToken::mint` from a NEO transfer). Either would move execution
        // back into the canonical interpreter mid-dispatch, so both decline.
        //
        // A failed state read proves nothing: only a confirmed plain-account
        // participant keeps acceleration eligible.
        let is_neo_token = native.name() == "NeoToken";
        let is_gas_token = native.name() == "GasToken";
        let faun_enabled = self.is_hardfork_enabled(Hardfork::HfFaun);
        let huyao_enabled = self.is_hardfork_enabled(Hardfork::HfHuyao);
        let zero_vm_amount = params.amount_i128().filter(|&amount| amount >= 0);
        let notif_headroom = if is_neo_token { 3 } else { 1 };
        let zero_vm_ready = deferred_entry
            && (is_gas_token || is_neo_token)
            && !crate::GasToken::has_watched_account()
            && self.profiler.is_none()
            && self.diagnostic.is_none()
            && !self.whitelisted
            && self.notifications().len().saturating_add(notif_headroom) <= MAX_NOTIFICATION_COUNT
            && zero_vm_amount.is_some();

        let (
            parts,
            cached_whitelist,
            cached_contract_unblocked,
            cached_sender_blocked,
            cached_recipient_blocked,
        ) = self.probe_direct_transfer_eligibility_caches(
            &contract_hash,
            &sender,
            &recipient,
            faun_enabled,
            is_neo_token && huyao_enabled,
            zero_vm_ready,
        );
        if !matches!(parts, Ok(true)) {
            return Err(DirectTransferDeclineReason::ParticipantKind);
        }
        if is_neo_token && huyao_enabled {
            for (participant, cached) in [
                (&sender, cached_sender_blocked),
                (&recipient, cached_recipient_blocked),
            ] {
                let blocked = match cached {
                    Some(b) => {
                        self.record_rw_blocked_account_read(participant, b);
                        Ok(b)
                    }
                    None => self.is_account_blocked_cached(participant),
                };
                if !matches!(blocked, Ok(false)) {
                    return Err(DirectTransferDeclineReason::ParticipantKind);
                }
            }
        }
        // Faun fixed-fee whitelisting changes both wrapper and native fees.
        // The first direct-dispatch version deliberately declines these calls.
        if faun_enabled {
            let fee_decision = match cached_whitelist {
                Some(decision) => {
                    self.record_rw_whitelist_read(&contract_hash);
                    Ok(decision)
                }
                None => self.whitelisted_native_fee(contract_hash, "transfer", 4),
            };
            if !matches!(fee_decision, Ok(None)) {
                return Err(DirectTransferDeclineReason::FixedFeeWhitelist);
            }
        }
        // Canonical execution charges one instruction per entry step plus the
        // native method entry. When the remaining budget cannot cover them the
        // direct path would report a different instruction count, so the
        // canonical interpreter stays responsible for the outcome.
        let required_instructions =
            params.entry_instructions.len() as u64 + NATIVE_METHOD_ENTRY_INSTRUCTIONS;
        if self.direct_transfer_instruction_budget() < required_instructions {
            return Err(DirectTransferDeclineReason::InstructionBudget);
        }
        let total_femto = if deferred_entry {
            let total_result =
                self.zero_vm_gas_transfer_total_femto(params, contract_hash, &native);
            let Some(total) = total_result else {
                return Err(DirectTransferDeclineReason::EngineState);
            };
            if self.fee_amount.saturating_sub(self.fee_consumed) < total {
                return Err(DirectTransferDeclineReason::EngineState);
            }
            total
        } else {
            0
        };
        let zero_vm_contract_unblocked = if zero_vm_ready {
            match cached_contract_unblocked {
                Some(blocked) => {
                    self.record_rw_blocked_account_read(&contract_hash, blocked);
                    !blocked
                }
                None => matches!(self.is_account_blocked_cached(&contract_hash), Ok(false)),
            }
        } else {
            false
        };
        Ok(PreparedDirectTransfer {
            contract_hash,
            sender,
            recipient,
            native,
            required_instructions,
            total_femto,
            entry_witness_authorized,
            zero_vm_contract_unblocked,
            zero_vm_amount,
        })
    }

    /// Batches shared native cache probes (participant contract presence, Policy
    /// fee whitelist, and blocked-account status) under a single mutex acquisition,
    /// then checks storage only on cache misses.
    #[allow(clippy::type_complexity)]
    fn probe_direct_transfer_eligibility_caches(
        &self,
        contract_hash: &UInt160,
        sender: &UInt160,
        recipient: &UInt160,
        check_whitelist: bool,
        check_participants_blocked: bool,
        check_contract_blocked: bool,
    ) -> (
        CoreResult<bool>,
        Option<Option<i64>>,
        Option<bool>,
        Option<bool>,
        Option<bool>,
    ) {
        if self.contracts.contains_key(sender)
            || self.contracts.contains_key(recipient)
            || self.native_registry.get(sender).is_some()
            || self.native_registry.get(recipient).is_some()
        {
            return (Ok(false), None, None, None, None);
        }
        const CONTRACT_MANAGEMENT_ID: i32 = -1;
        let can_cache_presence = !self.native_fee_cache_dirty
            && self.snapshot_cache.has_backing_store()
            && !self
                .snapshot_cache
                .has_pending_contract_writes(CONTRACT_MANAGEMENT_ID);
        let can_cache_policy = fees_events_native::native_fee_cache_enabled()
            && !self.native_fee_cache_dirty
            && self.snapshot_cache.has_backing_store()
            && !self
                .snapshot_cache
                .has_pending_contract_writes(self.policy_contract_id);
        let can_cache_whitelist = can_cache_policy && can_cache_presence;

        let (
            sender_cached,
            recipient_cached,
            cached_whitelist,
            cached_contract_blocked,
            cached_sender_blocked,
            cached_recipient_blocked,
        ) = if can_cache_presence || can_cache_policy {
            let cache = self.native_contract_cache.lock();
            (
                if can_cache_presence {
                    cache.contract_presence(sender)
                } else {
                    None
                },
                if can_cache_presence {
                    cache.contract_presence(recipient)
                } else {
                    None
                },
                if can_cache_whitelist && check_whitelist {
                    cache.whitelisted_fee(*contract_hash, "transfer", 4)
                } else {
                    None
                },
                if can_cache_policy && check_contract_blocked {
                    cache.blocked_account(contract_hash)
                } else {
                    None
                },
                if can_cache_policy && check_participants_blocked {
                    cache.blocked_account(sender)
                } else {
                    None
                },
                if can_cache_policy && check_participants_blocked {
                    cache.blocked_account(recipient)
                } else {
                    None
                },
            )
        } else {
            (None, None, None, None, None, None)
        };

        let parts = self.resolve_participants_plain(
            sender,
            recipient,
            sender_cached,
            recipient_cached,
            can_cache_presence,
        );
        (
            parts,
            cached_whitelist,
            cached_contract_blocked,
            cached_sender_blocked,
            cached_recipient_blocked,
        )
    }

    fn resolve_participants_plain(
        &self,
        sender: &UInt160,
        recipient: &UInt160,
        sender_cached: Option<bool>,
        recipient_cached: Option<bool>,
        can_cache: bool,
    ) -> CoreResult<bool> {
        if let Some(exists) = sender_cached {
            self.record_rw_contract_presence_read(sender, exists);
        }
        if let Some(exists) = recipient_cached {
            self.record_rw_contract_presence_read(recipient, exists);
        }
        if sender_cached == Some(true) || recipient_cached == Some(true) {
            return Ok(false);
        }
        let mut to_cache: [Option<(UInt160, bool)>; 2] = [None, None];
        let mut to_cache_len = 0usize;
        for (participant, cached) in [(sender, sender_cached), (recipient, recipient_cached)] {
            if cached.is_none() {
                let exists = self
                    .native_state_reader
                    .contract(self.snapshot_cache.as_ref(), participant)?
                    .is_some();
                if can_cache {
                    to_cache[to_cache_len] = Some((*participant, exists));
                    to_cache_len += 1;
                }
                if exists {
                    if to_cache_len > 0 {
                        let mut cache = self.native_contract_cache.lock();
                        for entry in to_cache[..to_cache_len].iter().flatten() {
                            cache.cache_contract_presence(entry.0, entry.1);
                        }
                    }
                    return Ok(false);
                }
            }
        }
        if to_cache_len > 0 {
            let mut cache = self.native_contract_cache.lock();
            for entry in to_cache[..to_cache_len].iter().flatten() {
                cache.cache_contract_presence(entry.0, entry.1);
            }
        }
        Ok(true)
    }

    /// Returns how many further instructions this engine may execute.
    fn direct_transfer_instruction_budget(&self) -> u64 {
        let engine = self.vm_engine.engine();
        engine
            .limits()
            .max_instructions
            .saturating_sub(engine.instructions_executed)
    }

    /// Charges `count` instructions exactly like the canonical instruction loop.
    ///
    /// `ExecutionEngine::execute_next_internal` is the only place canonical
    /// execution checks `max_instructions` and advances `instructions_executed`,
    /// and the direct path never reaches it. Charging here keeps an engine with
    /// a service-level instruction budget (RPC admission, probes) observing the
    /// same work under both strategies, including the same fault.
    fn charge_direct_instructions(&mut self, count: u64) -> VmResult<()> {
        let engine = self.vm_engine.engine_mut();
        let max_instructions = engine.limits().max_instructions;
        let executed = engine.instructions_executed;
        if count <= max_instructions.saturating_sub(executed) {
            engine.instructions_executed = executed + count;
            return Ok(());
        }
        for _ in 0..count {
            if engine.instructions_executed >= max_instructions {
                return Err(VmError::instruction_limit_exceeded(
                    engine.instructions_executed,
                    max_instructions,
                ));
            }
            engine.instructions_executed += 1;
        }
        Ok(())
    }

    /// Executes a previously parsed and eligibility-checked transfer without
    /// interpreting the entry stack-building instructions.
    ///
    /// This method never retries on the canonical engine. Once direct dispatch
    /// starts, errors become canonical VM faults and the ledger applies its
    /// normal transaction-overlay rollback rules. A `HALT` commits any native
    /// snapshot overlay left by the loaded entry script before returning.
    pub fn execute_direct_nep17_transfer(&mut self, params: &TransferParams) -> VMState {
        let result = self.execute_direct_nep17_transfer_inner(params);
        if let Err(error) = result {
            self.vm_engine.engine_mut().fault(error);
        }
        let mut state = self.state();
        // The loaded-script path opens a native overlay and finishes with a
        // hostless RET, so a successful transfer can leave writes on that
        // overlay. Commit them into the engine snapshot before returning HALT.
        if !Arc::ptr_eq(&self.snapshot_cache, &self.original_snapshot_cache) {
            if state == VMState::HALT
                && let Err(error) = self.snapshot_cache.commit_and_drain()
            {
                self.vm_engine
                    .engine_mut()
                    .fault(VmError::invalid_operation_msg(format!(
                        "direct transfer snapshot commit failed: {error}"
                    )));
                state = self.state();
            }
            self.snapshot_cache = Arc::clone(&self.original_snapshot_cache);
        }
        if state == VMState::FAULT {
            self.capture_fault_exception_from_vm();
        }
        state
    }

    /// Executes a strictly parsed NEP-17 transfer without pre-loading the entry
    /// script onto the VM invocation stack.
    ///
    /// For plain-account `GasToken` transfers without profiler/diagnostics, takes
    /// a zero-VM direct path (zero `ExecutionContext`/overlay allocation);
    /// otherwise falls back cleanly to deferred entry dispatch. Only when
    /// execution faults is `deferred_script` loaded so the canonical exception
    /// formatter emits the exact `[ip=... opcode=... eval_depth=...]` diagnostics.
    pub fn execute_direct_nep17_transfer_deferred(
        &mut self,
        params: &TransferParams,
        deferred_script: &[u8],
    ) -> VMState {
        if let Some(state) = self.try_execute_zero_vm_gas_transfer(params) {
            return state;
        }
        self.execute_direct_nep17_transfer_deferred_fallback(params, deferred_script)
    }

    /// Executes a pre-validated deferred NEP-17 transfer, skipping redundant
    /// native lookup and femtoGAS precomputation on the zero-VM `GasToken` path.
    pub(crate) fn execute_prepared_direct_nep17_transfer_deferred(
        &mut self,
        params: &TransferParams,
        prepared: &PreparedDirectTransfer,
        deferred_script: &[u8],
    ) -> VMState {
        if let Some(state) = self.try_execute_zero_vm_gas_transfer_prepared(params, prepared) {
            return state;
        }
        self.execute_direct_nep17_transfer_deferred_fallback(params, deferred_script)
    }

    fn execute_direct_nep17_transfer_deferred_fallback(
        &mut self,
        params: &TransferParams,
        deferred_script: &[u8],
    ) -> VMState {
        let mut fault_ip = 0usize;
        let result = self.execute_direct_nep17_transfer_deferred_inner(
            params,
            deferred_script,
            &mut fault_ip,
        );
        if let Err(error) = result {
            if self.vm_engine.engine().current_context().is_none()
                && self
                    .load_script(deferred_script.to_vec(), CallFlags::ALL, None)
                    .is_ok()
            {
                let _ = self.set_direct_instruction_pointer(fault_ip);
            }
            self.vm_engine.engine_mut().fault(error);
        }
        let state = self.state();
        if state == VMState::FAULT {
            self.capture_fault_exception_from_vm();
        }
        state
    }

    /// Executes a relaxed NEP-17 transfer without pre-loading the entry script.
    pub fn execute_direct_relaxed_nep17_transfer_deferred(
        &mut self,
        params: &RelaxedTransferParams,
        deferred_script: &[u8],
    ) -> VMState {
        match self.prepare_direct_relaxed_transfer_deferred(params) {
            Ok(prepared) => self.execute_prepared_direct_relaxed_nep17_transfer_deferred(
                params,
                &prepared,
                deferred_script,
            ),
            Err(_) => self
                .execute_direct_relaxed_nep17_transfer_deferred_fallback(params, deferred_script),
        }
    }

    /// Executes a pre-validated relaxed NEP-17 transfer, using zero-VM for plain
    /// `GasToken` transfers and deferred native stub execution for `NeoToken`.
    pub(crate) fn execute_prepared_direct_relaxed_nep17_transfer_deferred(
        &mut self,
        params: &RelaxedTransferParams,
        prepared: &PreparedDirectTransfer,
        deferred_script: &[u8],
    ) -> VMState {
        if let Some(state) =
            self.try_execute_zero_vm_gas_transfer_prepared_tail(prepared, params.tail)
        {
            return state;
        }
        self.execute_direct_relaxed_nep17_transfer_deferred_fallback(params, deferred_script)
    }

    fn execute_direct_relaxed_nep17_transfer_deferred_fallback(
        &mut self,
        params: &RelaxedTransferParams,
        deferred_script: &[u8],
    ) -> VMState {
        let mut fault_ip = 0usize;
        let result = self.execute_direct_relaxed_nep17_transfer_deferred_inner(
            params,
            deferred_script,
            &mut fault_ip,
        );
        if let Err(error) = result {
            if self.vm_engine.engine().current_context().is_none()
                && self
                    .load_script(deferred_script.to_vec(), CallFlags::ALL, None)
                    .is_ok()
            {
                let _ = self.set_direct_instruction_pointer(fault_ip);
            }
            self.vm_engine.engine_mut().fault(error);
        }
        let state = self.state();
        if state == VMState::FAULT {
            self.capture_fault_exception_from_vm();
        }
        state
    }

    fn zero_vm_relaxed_gas_transfer_total_femto(
        &mut self,
        params: &RelaxedTransferParams,
        contract_hash: UInt160,
        native: &Arc<dyn NativeContract>,
    ) -> Option<i128> {
        let mut entry_opcodes =
            [0u8; fast_path::nep17_parser::MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT];
        for (slot, instruction) in entry_opcodes
            .iter_mut()
            .zip(params.entry_instructions().iter())
        {
            *slot = instruction.opcode.byte();
        }
        let key = DirectTransferFeeCacheKey {
            native_id: native.id(),
            contract_hash,
            entry_opcodes,
            entry_len: params.entry_instruction_count as u8,
            hardfork_mask: self.active_hardfork_mask(),
            exec_fee_factor: self.exec_fee_factor,
            storage_price: self.storage_price,
            call_flags: self.call_flags.bits(),
            use_dynamic_pricing: self.use_dynamic_pricing,
        };
        if let Some(cache) = self.direct_transfer_fee_cache.as_ref()
            && cache.key == key
        {
            return Some(cache.total_femto);
        }

        let huyao_enabled = self.is_hardfork_enabled(Hardfork::HfHuyao);
        let contract_call_flags = self.call_flags;
        let exec_fee_factor = self.exec_fee_factor;
        let storage_price = self.storage_price;
        let use_dynamic_pricing = self.use_dynamic_pricing;

        let block_height = self.persisting_index();
        let method_meta = {
            let cache_arc = self.native_contract_cache();
            let mut cache = cache_arc.lock();
            cache
                .get_or_build(native.as_ref())
                .get_method_shared_with(
                    "transfer",
                    4,
                    |hf, h| self.is_hardfork_enabled_at(hf, h),
                    block_height,
                )
                .ok()??
        };
        let required_flags = CallFlags::from_bits(method_meta.required_call_flags)?;
        if !contract_call_flags.contains(required_flags) {
            return None;
        }
        let total_femto = compute_relaxed_nep17_transfer_femto(
            params,
            method_meta.cpu_fee,
            method_meta.storage_fee,
            exec_fee_factor,
            storage_price,
            huyao_enabled,
            use_dynamic_pricing,
        )?;

        self.direct_transfer_fee_cache = Some(DirectTransferFeeCache { key, total_femto });
        Some(total_femto)
    }

    fn zero_vm_gas_transfer_total_femto(
        &mut self,
        params: &TransferParams,
        contract_hash: UInt160,
        native: &Arc<dyn NativeContract>,
    ) -> Option<i128> {
        let mut entry_opcodes =
            [0u8; fast_path::nep17_parser::MAX_RELAXED_NEP17_ENTRY_INSTRUCTION_COUNT];
        for (slot, instruction) in entry_opcodes
            .iter_mut()
            .zip(params.entry_instructions.iter())
        {
            *slot = instruction.opcode.byte();
        }
        let key = DirectTransferFeeCacheKey {
            native_id: native.id(),
            contract_hash,
            entry_opcodes,
            entry_len: params.entry_instructions.len() as u8,
            hardfork_mask: self.active_hardfork_mask(),
            exec_fee_factor: self.exec_fee_factor,
            storage_price: self.storage_price,
            call_flags: self.call_flags.bits(),
            use_dynamic_pricing: self.use_dynamic_pricing,
        };
        if let Some(cache) = self.direct_transfer_fee_cache.as_ref()
            && cache.key == key
        {
            return Some(cache.total_femto);
        }

        let huyao_enabled = self.is_hardfork_enabled(Hardfork::HfHuyao);
        let contract_call_flags = self.call_flags;
        let exec_fee_factor = self.exec_fee_factor;
        let storage_price = self.storage_price;
        let use_dynamic_pricing = self.use_dynamic_pricing;

        let block_height = self.persisting_index();
        let method_meta = {
            let cache_arc = self.native_contract_cache();
            let mut cache = cache_arc.lock();
            cache
                .get_or_build(native.as_ref())
                .get_method_shared_with(
                    "transfer",
                    4,
                    |hf, h| self.is_hardfork_enabled_at(hf, h),
                    block_height,
                )
                .ok()??
        };
        let required_flags = CallFlags::from_bits(method_meta.required_call_flags)?;
        if !contract_call_flags.contains(required_flags) {
            return None;
        }
        let total_femto = compute_nep17_transfer_femto(
            params,
            method_meta.cpu_fee,
            method_meta.storage_fee,
            exec_fee_factor,
            storage_price,
            huyao_enabled,
            use_dynamic_pricing,
        )?;

        self.direct_transfer_fee_cache = Some(DirectTransferFeeCache { key, total_femto });
        Some(total_femto)
    }

    fn try_execute_zero_vm_gas_transfer_prepared(
        &mut self,
        _params: &TransferParams,
        prepared: &PreparedDirectTransfer,
    ) -> Option<VMState> {
        self.try_execute_zero_vm_gas_transfer_prepared_tail(prepared, TransferTail::Assert)
    }

    fn try_execute_zero_vm_gas_transfer_prepared_tail(
        &mut self,
        prepared: &PreparedDirectTransfer,
        tail: TransferTail,
    ) -> Option<VMState> {
        let name = prepared.native.name();
        let max_emitted = if name == "NeoToken" {
            3
        } else if name == "GasToken" {
            1
        } else {
            return None;
        };
        if self.profiler.is_some()
            || self.diagnostic.is_some()
            || self.whitelisted
            || self.notifications().len().saturating_add(max_emitted) > MAX_NOTIFICATION_COUNT
        {
            return None;
        }
        let amount = prepared.zero_vm_amount?;
        if !prepared.zero_vm_contract_unblocked || !prepared.entry_witness_authorized {
            return None;
        }
        let xfer = prepared
            .native
            .try_direct_transfer_plain_i128_preauthorized(
                self,
                &prepared.sender,
                &prepared.recipient,
                amount,
            );
        if !matches!(xfer, Ok(Some(true))) {
            return None;
        }

        self.add_femto_gas_i128(prepared.total_femto, true).ok()?;
        self.charge_direct_instructions(prepared.required_instructions)
            .ok()?;
        self.increment_invocation_counter(&prepared.contract_hash);
        if !tail.has_assert() {
            self.vm_engine
                .engine_mut()
                .result_stack_mut()
                .push(StackItem::from_bool(true))
                .ok()?;
        }
        self.vm_engine.engine_mut().set_state(VMState::HALT);
        Some(VMState::HALT)
    }

    fn try_execute_zero_vm_gas_transfer(&mut self, params: &TransferParams) -> Option<VMState> {
        if self.profiler.is_some()
            || self.diagnostic.is_some()
            || self.whitelisted
            || self.notifications().len() >= MAX_NOTIFICATION_COUNT
        {
            return None;
        }
        let amount = params.amount_i128().filter(|&value| value >= 0)?;
        let contract_hash = UInt160::from_bytes(params.contract_hash_bytes()).ok()?;
        let sender = UInt160::from_bytes(params.from_bytes()).ok()?;
        let recipient = UInt160::from_bytes(params.to_bytes()).ok()?;
        let native = self.native_registry.get(&contract_hash)?;
        let name = native.name();
        let max_emitted = if name == "NeoToken" {
            3
        } else if name == "GasToken" {
            1
        } else {
            return None;
        };
        if self.notifications().len().saturating_add(max_emitted) > MAX_NOTIFICATION_COUNT {
            return None;
        }
        if !matches!(self.is_account_blocked_cached(&contract_hash), Ok(false)) {
            return None;
        }
        let required_instructions =
            params.entry_instructions.len() as u64 + NATIVE_METHOD_ENTRY_INSTRUCTIONS;
        if self.direct_transfer_instruction_budget() < required_instructions {
            return None;
        }
        let total_femto = self.zero_vm_gas_transfer_total_femto(params, contract_hash, &native)?;
        if self.fee_amount.saturating_sub(self.fee_consumed) < total_femto {
            return None;
        }

        if !matches!(
            native.try_direct_transfer_plain_i128(self, &sender, &recipient, amount),
            Ok(Some(true))
        ) {
            return None;
        }

        self.add_femto_gas_i128(total_femto, true).ok()?;
        self.charge_direct_instructions(required_instructions)
            .ok()?;
        self.increment_invocation_counter(&contract_hash);
        self.vm_engine.engine_mut().set_state(VMState::HALT);
        Some(VMState::HALT)
    }

    /// Returns whether a trivial `[]` / `RET` / `NOP* [RET]` script can complete
    /// without creating a VM `ExecutionContext` (never used for faults or tight
    /// budget / instruction limits, which stay on the canonical path).
    pub fn can_execute_trivial_ret(&self, params: TrivialRetParams) -> bool {
        if self.state() != VMState::BREAK
            || !self.vm_engine.engine().invocation_stack().is_empty()
            || self.profiler.is_some()
            || self.diagnostic.is_some()
            || self.whitelisted
        {
            return false;
        }
        let required_instructions = u64::from(params.nop_count) + u64::from(params.has_ret);
        if self.direct_transfer_instruction_budget() < required_instructions {
            return false;
        }
        let total_femto = self.trivial_ret_total_femto(params);
        self.fee_amount.saturating_sub(self.fee_consumed) >= total_femto
    }

    fn trivial_ret_total_femto(&self, params: TrivialRetParams) -> i128 {
        compute_trivial_ret_femto(params, self.exec_fee_factor, self.use_dynamic_pricing)
    }

    /// Executes a trivial `[]` / `RET` / `NOP* [RET]` script directly without
    /// loading a VM script context, returning `None` when canonical fallback is needed.
    pub fn execute_trivial_ret_deferred(&mut self, params: TrivialRetParams) -> Option<VMState> {
        if !self.can_execute_trivial_ret(params) {
            return None;
        }
        let total_femto = self.trivial_ret_total_femto(params);
        let required_instructions = u64::from(params.nop_count) + u64::from(params.has_ret);
        self.add_femto_gas_i128(total_femto, true).ok()?;
        self.charge_direct_instructions(required_instructions)
            .ok()?;
        self.vm_engine.engine_mut().set_state(VMState::HALT);
        Some(VMState::HALT)
    }

    /// Charges one instruction exactly like the canonical hooks do.
    ///
    /// Before `HF_Huyao` the v3.10 opcode table applies up front
    /// (`pre_execute_instruction`); since `HF_Huyao` the `OpcodeV1` coefficient
    /// is charged from the `RunStats` the interpreter would have collected
    /// (`post_execute_instruction`, which neo-vm runs even when the
    /// instruction faulted). `stats` must therefore carry the values the
    /// canonical handler records — only `PACK` and `ASSERT` need non-default
    /// stats in the transfer template.
    fn charge_direct_instruction(&mut self, opcode: OpCode, stats: &RunStats) -> VmResult<()> {
        self.capture_whitelisted();
        if self.use_dynamic_pricing {
            let price = self.opcode_v1(i64::from(self.exec_fee_factor), opcode.byte(), stats);
            self.add_femto_gas(price, true)
                .map_err(map_core_error_to_vm_error)
        } else {
            let price = Self::get_opcode_price(opcode.byte());
            if price > 0 {
                self.add_cpu_fee(price).map_err(map_core_error_to_vm_error)
            } else {
                Ok(())
            }
        }
    }

    fn execute_direct_relaxed_nep17_transfer_deferred_inner(
        &mut self,
        params: &RelaxedTransferParams,
        deferred_script: &[u8],
        fault_ip: &mut usize,
    ) -> VmResult<()> {
        let entry_hash = UInt160::from_script(deferred_script);
        let mut native_overlay = None;
        for instruction in params.entry_instructions() {
            *fault_ip = instruction.offset;
            self.charge_direct_instructions(1)?;
            match instruction.opcode {
                OpCode::SYSCALL => {
                    self.charge_direct_instruction(OpCode::SYSCALL, &RunStats::new())?;
                    native_overlay =
                        self.direct_native_contract_call_deferred_relaxed(params, entry_hash)?;
                }
                OpCode::ASSERT => {
                    let before = self.vm_engine.engine().reference_counter().signed_count() as i64;
                    let assertion = self.vm_engine.engine_mut().result_stack_mut().pop()?;
                    let succeeded = assertion.as_boolean()?;
                    let mut stats = RunStats::new();
                    if succeeded {
                        stats.collect_ref_delta(
                            (before
                                - self.vm_engine.engine().reference_counter().signed_count() as i64)
                                as i32,
                        );
                    }
                    self.charge_direct_instruction(OpCode::ASSERT, &stats)?;
                    if !succeeded {
                        drop(native_overlay.take());
                        let _ = self.load_script(deferred_script.to_vec(), CallFlags::ALL, None);
                        let _ = self.set_direct_instruction_pointer(instruction.offset);
                        return Err(VmError::AssertFailed);
                    }
                    if let Some(overlay) = native_overlay.take() {
                        overlay.commit_and_drain().map_err(|error| {
                            VmError::invalid_operation_msg(format!(
                                "cross-contract snapshot commit failed: {error}"
                            ))
                        })?;
                    }
                }
                OpCode::RET => {
                    self.charge_direct_instruction(OpCode::RET, &RunStats::new())?;
                }
                opcode => {
                    let mut stats = RunStats::new();
                    if opcode == OpCode::PACK {
                        stats.collect_op_length(TEMPLATE_PACKED_ITEMS);
                    }
                    self.charge_direct_instruction(opcode, &stats)?;
                }
            }
        }
        if let Some(overlay) = native_overlay.take() {
            overlay.commit_and_drain().map_err(|error| {
                VmError::invalid_operation_msg(format!(
                    "cross-contract snapshot commit failed: {error}"
                ))
            })?;
        }
        Ok(())
    }

    fn execute_direct_nep17_transfer_deferred_inner(
        &mut self,
        params: &TransferParams,
        deferred_script: &[u8],
        fault_ip: &mut usize,
    ) -> VmResult<()> {
        let entry_hash = UInt160::from_script(deferred_script);
        let mut native_overlay = None;
        for instruction in &params.entry_instructions {
            *fault_ip = instruction.offset;
            self.charge_direct_instructions(1)?;
            match instruction.opcode {
                OpCode::SYSCALL => {
                    self.charge_direct_instruction(OpCode::SYSCALL, &RunStats::new())?;
                    native_overlay =
                        self.direct_native_contract_call_deferred(params, entry_hash)?;
                }
                OpCode::ASSERT => {
                    let before = self.vm_engine.engine().reference_counter().signed_count() as i64;
                    let assertion = self.vm_engine.engine_mut().result_stack_mut().pop()?;
                    let succeeded = assertion.as_boolean()?;
                    let mut stats = RunStats::new();
                    if succeeded {
                        stats.collect_ref_delta(
                            (before
                                - self.vm_engine.engine().reference_counter().signed_count() as i64)
                                as i32,
                        );
                    }
                    self.charge_direct_instruction(OpCode::ASSERT, &stats)?;
                    if !succeeded {
                        drop(native_overlay.take());
                        let _ = self.load_script(deferred_script.to_vec(), CallFlags::ALL, None);
                        let _ = self.set_direct_instruction_pointer(instruction.offset);
                        return Err(VmError::AssertFailed);
                    }
                    if let Some(overlay) = native_overlay.take() {
                        overlay.commit_and_drain().map_err(|error| {
                            VmError::invalid_operation_msg(format!(
                                "cross-contract snapshot commit failed: {error}"
                            ))
                        })?;
                    }
                }
                opcode => {
                    let mut stats = RunStats::new();
                    if opcode == OpCode::PACK {
                        stats.collect_op_length(TEMPLATE_PACKED_ITEMS);
                    }
                    self.charge_direct_instruction(opcode, &stats)?;
                }
            }
        }
        // `direct_native_contract_call_deferred` already unloaded the sole
        // native context and set `VMState::HALT`.
        Ok(())
    }

    fn execute_direct_nep17_transfer_inner(&mut self, params: &TransferParams) -> VmResult<()> {
        for instruction in &params.entry_instructions {
            self.set_direct_instruction_pointer(instruction.offset)?;
            self.charge_direct_instructions(1)?;
            match instruction.opcode {
                OpCode::SYSCALL => {
                    self.charge_direct_instruction(OpCode::SYSCALL, &RunStats::new())?;
                    self.direct_native_contract_call(params)?;
                }
                OpCode::ASSERT => {
                    // The canonical ASSERT records the pop's reference delta on
                    // the success path only, and the post hook still charges
                    // the instruction when the assert faults (neo-vm runs it
                    // in a `finally`), so the charge precedes the fault here.
                    let before = self.vm_engine.engine().reference_counter().signed_count() as i64;
                    let assertion = self.vm_engine.engine_mut().pop()?;
                    let succeeded = assertion.as_boolean()?;
                    let mut stats = RunStats::new();
                    if succeeded {
                        stats.collect_ref_delta(
                            (before
                                - self.vm_engine.engine().reference_counter().signed_count() as i64)
                                as i32,
                        );
                    }
                    self.charge_direct_instruction(OpCode::ASSERT, &stats)?;
                    if !succeeded {
                        return Err(VmError::AssertFailed);
                    }
                }
                opcode => {
                    let mut stats = RunStats::new();
                    if opcode == OpCode::PACK {
                        stats.collect_op_length(TEMPLATE_PACKED_ITEMS);
                    }
                    self.charge_direct_instruction(opcode, &stats)?;
                }
            }
        }
        self.set_direct_instruction_pointer(params.entry_end_offset)?;
        // The entry script ends with an implicit RET: no RET opcode fee, but
        // canonical result-stack transfer and snapshot commit are required.
        control::ret(self.vm_engine.engine_mut(), &Instruction::ret())
    }

    fn prepare_direct_native_transfer_call(
        &mut self,
        params: &TransferParams,
    ) -> VmResult<(UInt160, Vec<StackItem>)> {
        // C# `System.Contract.Call` price: the `InteropPriceAttribute`
        // coefficient since `HF_Huyao`, the static descriptor price before it
        // (mirrors `invoke_syscall`).
        if self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let femto_gas = op_code_prices_v1::CONTRACT_CALL_PRICE
                .checked_mul(i64::from(self.exec_fee_factor))
                .ok_or_else(|| VmError::invalid_operation_msg("Syscall price overflow"))?;
            self.add_femto_gas(femto_gas, true)
                .map_err(map_core_error_to_vm_error)?;
        } else {
            self.add_cpu_fee(SYSTEM_CONTRACT_CALL_PRICE)
                .map_err(map_core_error_to_vm_error)?;
        }
        let contract_hash = UInt160::from_bytes(params.contract_hash_bytes())
            .map_err(|error| contract_call_vm_error(error.to_string()))?;
        let args = vec![
            StackItem::from_byte_string(params.from.to_vec()),
            StackItem::from_byte_string(params.to.to_vec()),
            params.amount_stack_item(),
            StackItem::null(),
        ];
        Ok((contract_hash, args))
    }

    fn prepare_direct_native_relaxed_transfer_call(
        &mut self,
        params: &RelaxedTransferParams,
    ) -> VmResult<(UInt160, Vec<StackItem>)> {
        if self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let femto_gas = op_code_prices_v1::CONTRACT_CALL_PRICE
                .checked_mul(i64::from(self.exec_fee_factor))
                .ok_or_else(|| VmError::invalid_operation_msg("Syscall price overflow"))?;
            self.add_femto_gas(femto_gas, true)
                .map_err(map_core_error_to_vm_error)?;
        } else {
            self.add_cpu_fee(SYSTEM_CONTRACT_CALL_PRICE)
                .map_err(map_core_error_to_vm_error)?;
        }
        let contract_hash = UInt160::from_bytes(params.contract_hash_bytes())
            .map_err(|error| contract_call_vm_error(error.to_string()))?;
        let args = vec![
            StackItem::from_byte_string(params.from.to_vec()),
            StackItem::from_byte_string(params.to.to_vec()),
            params.amount_stack_item(),
            params.data_stack_item(),
        ];
        Ok((contract_hash, args))
    }

    fn direct_native_contract_call_deferred_relaxed(
        &mut self,
        params: &RelaxedTransferParams,
        entry_hash: UInt160,
    ) -> VmResult<Option<Arc<PersistenceDataCache>>> {
        let (contract_hash, args) = self.prepare_direct_native_relaxed_transfer_call(params)?;
        let overlay = self
            .call_direct_native_transfer_deferred(&contract_hash, args, entry_hash)
            .map_err(|error| contract_call_vm_error(error.to_string()))?;
        self.run_direct_native_transfer_stub()?;
        Ok(overlay)
    }

    fn direct_native_contract_call_deferred(
        &mut self,
        params: &TransferParams,
        entry_hash: UInt160,
    ) -> VmResult<Option<Arc<PersistenceDataCache>>> {
        let (contract_hash, args) = self.prepare_direct_native_transfer_call(params)?;
        let overlay = self
            .call_direct_native_transfer_deferred(&contract_hash, args, entry_hash)
            .map_err(|error| contract_call_vm_error(error.to_string()))?;
        self.run_direct_native_transfer_stub()?;
        Ok(overlay)
    }

    fn direct_native_contract_call(&mut self, params: &TransferParams) -> VmResult<()> {
        let (contract_hash, args) = self.prepare_direct_native_transfer_call(params)?;
        self.call_contract_dynamic(&contract_hash, "transfer", CallFlags::ALL, args)
            .map_err(|error| contract_call_vm_error(error.to_string()))?;
        self.run_direct_native_transfer_stub()
    }

    fn run_direct_native_transfer_stub(&mut self) -> VmResult<()> {
        // Native ABI methods are tiny PUSH0; CallNative; RET scripts. Reuse the
        // real host syscall to preserve Any serialization, null masks, native
        // fees, witness checks, return conversion, notifications, and logs.
        let native_offset = self
            .vm_engine
            .engine()
            .current_context()
            .ok_or_else(|| VmError::invalid_operation_msg("No native execution context"))?
            .instruction_pointer();
        self.charge_direct_instructions(1)?;
        self.charge_direct_instruction(OpCode::PUSH0, &RunStats::new())?;
        self.vm_engine.engine_mut().push(StackItem::from_int(0))?;
        self.set_direct_instruction_pointer(native_offset + 1)?;
        self.charge_direct_instructions(1)?;
        self.charge_direct_instruction(OpCode::SYSCALL, &RunStats::new())?;
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let syscall_res = vm.on_syscall_with_host(
            neo_vm::interop_hash("System.Contract.CallNative"),
            Some(self),
        );
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        syscall_res?;
        self.set_direct_instruction_pointer(native_offset + 6)?;
        self.charge_direct_instructions(1)?;
        self.charge_direct_instruction(OpCode::RET, &RunStats::new())?;
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let ret_res = control::ret_with_host(&mut vm, Some(self));
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        ret_res
    }

    fn set_direct_instruction_pointer(&mut self, offset: usize) -> VmResult<()> {
        let context = self
            .vm_engine
            .engine_mut()
            .current_context_mut()
            .ok_or_else(|| VmError::invalid_operation_msg("No current execution context"))?;
        context.set_instruction_pointer(offset);
        Ok(())
    }
}

fn contract_call_vm_error(error: String) -> VmError {
    interop_service_error("System.Contract.Call", error)
}

#[inline]
fn instruction_femto_gas_for(
    exec_fee_factor: u32,
    use_dynamic_pricing: bool,
    opcode: OpCode,
    stats: &RunStats,
) -> i128 {
    if use_dynamic_pricing {
        let price = op_code_prices_v1::DEFAULT_DYNAMIC_PRICE_TABLE
            .get(opcode.byte())
            .map_or(
                op_code_prices_v1::STATIC_COEFFICIENTS[opcode.byte() as usize],
                |calc| calc(stats),
            );
        i128::from(i64::from(exec_fee_factor).saturating_mul(price))
    } else {
        let price = ApplicationEngine::get_opcode_price(opcode.byte());
        if price > 0 {
            i128::from(price) * i128::from(exec_fee_factor) * i128::from(OPCODE_PRICE_MULTIPLIER)
        } else {
            0
        }
    }
}

/// Computes the exact femtoGAS fee consumed by a successful zero-VM NEP-17 transfer.
pub fn compute_nep17_transfer_femto(
    params: &TransferParams,
    cpu_fee: i64,
    storage_fee: i64,
    exec_fee_factor: u32,
    storage_price: u32,
    huyao_enabled: bool,
    use_dynamic_pricing: bool,
) -> Option<i128> {
    if cpu_fee < 0 || storage_fee < 0 {
        return None;
    }
    let exec_factor = i128::from(exec_fee_factor);
    let mut total_femto = 0i128;
    for instruction in &params.entry_instructions {
        if instruction.opcode == OpCode::ASSERT {
            break;
        }
        let mut stats = RunStats::new();
        if instruction.opcode == OpCode::PACK {
            stats.collect_op_length(TEMPLATE_PACKED_ITEMS);
        }
        total_femto = total_femto.checked_add(instruction_femto_gas_for(
            exec_fee_factor,
            use_dynamic_pricing,
            instruction.opcode,
            &stats,
        ))?;
        if instruction.opcode == OpCode::SYSCALL {
            let call_femto = if huyao_enabled {
                i128::from(op_code_prices_v1::CONTRACT_CALL_PRICE).checked_mul(exec_factor)?
            } else {
                i128::from(SYSTEM_CONTRACT_CALL_PRICE)
                    .checked_mul(exec_factor)?
                    .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))?
            };
            total_femto = total_femto.checked_add(call_femto)?;
        }
    }

    let default_stats = RunStats::new();
    total_femto = total_femto.checked_add(instruction_femto_gas_for(
        exec_fee_factor,
        use_dynamic_pricing,
        OpCode::PUSH0,
        &default_stats,
    ))?;
    total_femto = total_femto.checked_add(instruction_femto_gas_for(
        exec_fee_factor,
        use_dynamic_pricing,
        OpCode::SYSCALL,
        &default_stats,
    ))?;
    if huyao_enabled {
        let call_native =
            i128::from(op_code_prices_v1::CALL_NATIVE_PRICE).checked_mul(exec_factor)?;
        total_femto = total_femto.checked_add(call_native)?;
    }

    if cpu_fee != 0 || storage_fee != 0 {
        let cpu_pico = i128::from(cpu_fee).checked_mul(exec_factor)?;
        let storage_pico = i128::from(storage_fee)
            .checked_mul(i128::from(storage_price))?
            .checked_mul(i128::from(FEE_FACTOR))?;
        let native_femto = cpu_pico
            .checked_add(storage_pico)?
            .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))?;
        total_femto = total_femto.checked_add(native_femto)?;
    }

    total_femto = total_femto.checked_add(instruction_femto_gas_for(
        exec_fee_factor,
        use_dynamic_pricing,
        OpCode::RET,
        &default_stats,
    ))?;

    let mut assert_stats = RunStats::new();
    assert_stats.collect_ref_delta(1);
    total_femto = total_femto.checked_add(instruction_femto_gas_for(
        exec_fee_factor,
        use_dynamic_pricing,
        OpCode::ASSERT,
        &assert_stats,
    ))?;

    Some(total_femto)
}

/// Computes the exact femtoGAS fee consumed by a trivial `[]` / `RET` / `NOP* [RET]` script.
#[must_use]
pub fn compute_trivial_ret_femto(
    params: TrivialRetParams,
    exec_fee_factor: u32,
    use_dynamic_pricing: bool,
) -> i128 {
    let default_stats = RunStats::new();
    let nop_femto = instruction_femto_gas_for(
        exec_fee_factor,
        use_dynamic_pricing,
        OpCode::NOP,
        &default_stats,
    );
    let ret_femto = if params.has_ret {
        instruction_femto_gas_for(
            exec_fee_factor,
            use_dynamic_pricing,
            OpCode::RET,
            &default_stats,
        )
    } else {
        0
    };
    nop_femto
        .saturating_mul(i128::from(params.nop_count))
        .saturating_add(ret_femto)
}

/// Computes the exact femtoGAS fee consumed by a successful relaxed zero-VM NEP-17 transfer.
pub fn compute_relaxed_nep17_transfer_femto(
    params: &RelaxedTransferParams,
    cpu_fee: i64,
    storage_fee: i64,
    exec_fee_factor: u32,
    storage_price: u32,
    huyao_enabled: bool,
    use_dynamic_pricing: bool,
) -> Option<i128> {
    if cpu_fee < 0 || storage_fee < 0 {
        return None;
    }
    let exec_factor = i128::from(exec_fee_factor);
    let mut total_femto = 0i128;
    for instruction in params.entry_instructions() {
        if matches!(instruction.opcode, OpCode::ASSERT | OpCode::RET) {
            break;
        }
        let mut stats = RunStats::new();
        if instruction.opcode == OpCode::PACK {
            stats.collect_op_length(TEMPLATE_PACKED_ITEMS);
        }
        total_femto = total_femto.checked_add(instruction_femto_gas_for(
            exec_fee_factor,
            use_dynamic_pricing,
            instruction.opcode,
            &stats,
        ))?;
        if instruction.opcode == OpCode::SYSCALL {
            let call_femto = if huyao_enabled {
                i128::from(op_code_prices_v1::CONTRACT_CALL_PRICE).checked_mul(exec_factor)?
            } else {
                i128::from(SYSTEM_CONTRACT_CALL_PRICE)
                    .checked_mul(exec_factor)?
                    .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))?
            };
            total_femto = total_femto.checked_add(call_femto)?;
        }
    }

    let default_stats = RunStats::new();
    total_femto = total_femto.checked_add(instruction_femto_gas_for(
        exec_fee_factor,
        use_dynamic_pricing,
        OpCode::PUSH0,
        &default_stats,
    ))?;
    total_femto = total_femto.checked_add(instruction_femto_gas_for(
        exec_fee_factor,
        use_dynamic_pricing,
        OpCode::SYSCALL,
        &default_stats,
    ))?;
    if huyao_enabled {
        let call_native =
            i128::from(op_code_prices_v1::CALL_NATIVE_PRICE).checked_mul(exec_factor)?;
        total_femto = total_femto.checked_add(call_native)?;
    }

    if cpu_fee != 0 || storage_fee != 0 {
        let cpu_pico = i128::from(cpu_fee).checked_mul(exec_factor)?;
        let storage_pico = i128::from(storage_fee)
            .checked_mul(i128::from(storage_price))?
            .checked_mul(i128::from(FEE_FACTOR))?;
        let native_femto = cpu_pico
            .checked_add(storage_pico)?
            .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))?;
        total_femto = total_femto.checked_add(native_femto)?;
    }

    total_femto = total_femto.checked_add(instruction_femto_gas_for(
        exec_fee_factor,
        use_dynamic_pricing,
        OpCode::RET,
        &default_stats,
    ))?;

    if params.tail.has_assert() {
        let mut assert_stats = RunStats::new();
        assert_stats.collect_ref_delta(1);
        total_femto = total_femto.checked_add(instruction_femto_gas_for(
            exec_fee_factor,
            use_dynamic_pricing,
            OpCode::ASSERT,
            &assert_stats,
        ))?;
    }
    if params.tail.has_ret() {
        total_femto = total_femto.checked_add(instruction_femto_gas_for(
            exec_fee_factor,
            use_dynamic_pricing,
            OpCode::RET,
            &default_stats,
        ))?;
    }

    Some(total_femto)
}

#[cfg(test)]
mod relaxed_nep17_tests {
    use super::*;
    use crate::native::{GasToken, NativeContract, PolicyContract};
    use neo_primitives::WitnessScope;
    use neo_protocol::ProtocolSettings;
    use neo_protocol::payloads::{Block, Header, Signer, Witness};
    use neo_vm::ScriptBuilder;

    fn build_relaxed_script(
        data_kind: u8,
        from: &UInt160,
        to: &UInt160,
        amount: i64,
        contract: &UInt160,
        tail: TransferTail,
    ) -> Vec<u8> {
        let mut builder = ScriptBuilder::new();
        match data_kind {
            0 => {
                builder.emit_opcode(OpCode::PUSHNULL);
            }
            1 => {
                builder.emit_opcode(OpCode::PUSH0);
            }
            _ => {
                builder.emit_push(&[]);
            }
        }
        builder.emit_push_int(amount);
        builder.emit_push(&to.to_bytes());
        builder.emit_push(&from.to_bytes());
        builder.emit_push_int(4);
        builder.emit_opcode(OpCode::PACK);
        builder.emit_push_int(15);
        builder.emit_push(b"transfer");
        builder.emit_push(&contract.to_bytes());
        builder
            .emit_syscall("System.Contract.Call")
            .expect("syscall");
        if tail.has_assert() {
            builder.emit_opcode(OpCode::ASSERT);
        }
        if tail.has_ret() {
            builder.emit_opcode(OpCode::RET);
        }
        builder.to_array()
    }

    #[test]
    fn relaxed_nep17_fee_and_instructions_match_canonical_across_hardforks() {
        let gas = GasToken::new();
        let gas_hash = gas.hash();
        let policy = PolicyContract::new();
        let sender = UInt160::from([0x11; 20]);
        let recipient = UInt160::from([0x22; 20]);

        for (label, faun_active, huyao_active) in [
            ("pre_faun", false, false),
            ("faun", true, false),
            ("huyao", true, true),
        ] {
            let mut settings = ProtocolSettings::testnet();
            settings.hardforks.clear();
            if faun_active {
                settings.hardforks.insert(Hardfork::HfFaun, 0);
            }
            if huyao_active {
                settings.hardforks.insert(Hardfork::HfHuyao, 0);
            }
            let block_index = 10u32;
            let mut header = Header::new();
            header.set_index(block_index);
            header.witness = Witness::new();
            let block = Arc::new(Block::from_parts(header, Vec::new()));

            for tail in [
                TransferTail::None,
                TransferTail::Ret,
                TransferTail::Assert,
                TransferTail::AssertRet,
            ] {
                for data_kind in [0u8, 1u8, 2u8] {
                    let snapshot = Arc::new(PersistenceDataCache::new(false));
                    if huyao_active {
                        for hf in [Hardfork::HfFaun, Hardfork::HfHuyao] {
                            snapshot.add(
                                neo_storage::StorageKey::from_prefix_and_suffix(
                                    PolicyContract::ID,
                                    PolicyContract::PREFIX_HARDFORK,
                                    hf.raw_name().as_bytes(),
                                ),
                                neo_storage::StorageItem::from_bytes(Vec::new()),
                            );
                        }
                    }
                    let (acct_key, acct_item) =
                        GasToken::encode_account_entry_i128(&sender, 1_000_000_000);
                    snapshot.add(acct_key, acct_item);
                    snapshot.add(
                        GasToken::encode_total_supply_entry_i128(1_000_000_000).0,
                        GasToken::encode_total_supply_entry_i128(1_000_000_000).1,
                    );
                    let script =
                        build_relaxed_script(data_kind, &sender, &recipient, 100, &gas_hash, tail);
                    let params =
                        Nep17Parser::parse_relaxed_transfer_script(&script).expect("parse relaxed");
                    assert_eq!(params.tail, tail);

                    let mut tx = Transaction::new();
                    tx.set_system_fee(100_000_000);
                    tx.set_valid_until_block(100);
                    tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
                    tx.set_witnesses(vec![Witness::new()]);
                    tx.set_script(script.clone());

                    let mut engine = ApplicationEngine::new_with_shared_block(
                        TriggerType::Application,
                        Some(Arc::new(tx) as Arc<dyn Verifiable>),
                        Arc::clone(&snapshot),
                        Some(Arc::clone(&block)),
                        Arc::new(settings.clone()),
                        100_000_000,
                        None,
                        crate::default_native_services(),
                    )
                    .expect("engine");
                    assert_eq!(engine.is_hardfork_enabled(Hardfork::HfFaun), faun_active);
                    assert_eq!(engine.is_hardfork_enabled(Hardfork::HfHuyao), huyao_active);
                    engine
                        .load_script(script, CallFlags::ALL, None)
                        .expect("load");
                    assert_eq!(
                        engine.execute_allow_fault(),
                        VMState::HALT,
                        "{label} tail={tail:?} data_kind={data_kind}"
                    );
                    if tail.has_assert() {
                        assert!(engine.result_stack().is_empty());
                    } else {
                        assert_eq!(engine.result_stack().len(), 1);
                        assert!(engine.result_stack().peek(0).unwrap().as_bool().unwrap());
                    }

                    let (exec_fee_factor, storage_price) = policy
                        .get_fee_settings_snapshot(snapshot.as_ref(), faun_active)
                        .expect("fee settings");
                    let method_meta = NativeContractsCache::default()
                        .get_or_build(&gas)
                        .get_method_shared_with(
                            "transfer",
                            4,
                            |hf, _| {
                                (hf == Hardfork::HfFaun && faun_active)
                                    || (hf == Hardfork::HfHuyao && huyao_active)
                            },
                            block_index,
                        )
                        .expect("method lookup")
                        .expect("transfer method");
                    let expected_femto = compute_relaxed_nep17_transfer_femto(
                        &params,
                        method_meta.cpu_fee,
                        method_meta.storage_fee,
                        exec_fee_factor,
                        storage_price,
                        huyao_active,
                        huyao_active,
                    )
                    .expect("compute fee");
                    assert_eq!(
                        expected_femto,
                        engine.fee_consumed_femto(),
                        "femtoGAS mismatch for {label} tail={tail:?} data_kind={data_kind}"
                    );
                    assert_eq!(
                        params.entry_instruction_count as u64 + NATIVE_METHOD_ENTRY_INSTRUCTIONS,
                        engine.vm_engine.engine().instructions_executed,
                        "instruction count mismatch for {label} tail={tail:?} data_kind={data_kind}"
                    );
                }
            }
        }
    }

    #[test]
    fn relaxed_direct_dispatch_matches_canonical_for_gas_and_neo_in_verify_mode() {
        use crate::application_engine::execution_strategy::{
            CanonicalVerificationSource, ExecutionMode, ExecutionRequest,
            execute_application_script,
        };
        use crate::native::NeoToken;

        struct LocalVerifySource {
            snapshot: Arc<PersistenceDataCache>,
            block: Arc<Block>,
            settings: Arc<ProtocolSettings>,
            tx: Arc<dyn Verifiable>,
            system_fee: i64,
        }

        impl CanonicalVerificationSource for LocalVerifySource {
            fn execute_canonical(
                &self,
                script: &[u8],
            ) -> std::result::Result<ApplicationEngine, String> {
                let mut engine = ApplicationEngine::new_with_shared_block(
                    TriggerType::Application,
                    Some(Arc::clone(&self.tx)),
                    Arc::new(self.snapshot.fork_isolated()),
                    Some(Arc::clone(&self.block)),
                    Arc::clone(&self.settings),
                    self.system_fee,
                    None,
                    crate::default_native_services(),
                )
                .map_err(|e| e.to_string())?;
                engine
                    .load_script(script.to_vec(), CallFlags::ALL, None)
                    .map_err(|e| e.to_string())?;
                engine.execute_allow_fault();
                Ok(engine)
            }
        }

        let gas = GasToken::new();
        let neo = NeoToken::new();
        let gas_hash = gas.hash();
        let neo_hash = neo.hash();
        let sender = UInt160::from([0x31; 20]);
        let recipient = UInt160::from([0x42; 20]);
        let settings = Arc::new(ProtocolSettings::testnet());
        let mut header = Header::new();
        header.set_index(10);
        header.witness = Witness::new();
        let block = Arc::new(Block::from_parts(header, Vec::new()));

        for (label, contract_hash, is_neo) in [("GAS", gas_hash, false), ("NEO", neo_hash, true)] {
            for tail in [
                TransferTail::None,
                TransferTail::Ret,
                TransferTail::Assert,
                TransferTail::AssertRet,
            ] {
                for (data_kind, amount) in [(0u8, 100i64), (1u8, 0i64), (2u8, 50i64)] {
                    let snapshot = Arc::new(PersistenceDataCache::new(false));
                    if is_neo {
                        let s_key = neo_storage::StorageKey::create_with_uint160(
                            NeoToken::ID,
                            crate::native::fungible_token::PREFIX_ACCOUNT,
                            &sender,
                        );
                        let value = neo_vm::StackValue::Struct(vec![
                            neo_vm::StackValue::BigInteger(1_000i64.to_le_bytes().to_vec()),
                            neo_vm::StackValue::Integer(1),
                            neo_vm::StackValue::Null,
                            neo_vm::StackValue::BigInteger(vec![]),
                        ]);
                        let bytes = crate::native::helpers::serialize_stack_value_native(&value)
                            .expect("encode neo account");
                        snapshot.add(s_key, neo_storage::StorageItem::from_bytes(bytes));
                        let (ts_key, ts_item) = GasToken::encode_total_supply_entry_i128(0);
                        snapshot.add(ts_key, ts_item);
                        let gas_per_block_key = neo_storage::StorageKey::create_with_bytes(
                            NeoToken::ID,
                            29,
                            &0u32.to_be_bytes(),
                        );
                        snapshot.add(
                            gas_per_block_key,
                            neo_storage::StorageItem::from_bytes(
                                500_000_000i64.to_le_bytes().to_vec(),
                            ),
                        );
                    } else {
                        let (s_key, s_item) =
                            GasToken::encode_account_entry_i128(&sender, 1_000_000_000);
                        snapshot.add(s_key, s_item);
                        let (ts_key, ts_item) =
                            GasToken::encode_total_supply_entry_i128(1_000_000_000);
                        snapshot.add(ts_key, ts_item);
                    }

                    let script = build_relaxed_script(
                        data_kind,
                        &sender,
                        &recipient,
                        amount,
                        &contract_hash,
                        tail,
                    );
                    let params =
                        Nep17Parser::parse_relaxed_transfer_script(&script).expect("parse relaxed");
                    let mut tx = Transaction::new();
                    tx.set_system_fee(100_000_000);
                    tx.set_valid_until_block(100);
                    tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
                    tx.set_witnesses(vec![Witness::new()]);
                    tx.set_script(script.clone());
                    let tx_arc: Arc<dyn Verifiable> = Arc::new(tx);

                    let source = LocalVerifySource {
                        snapshot: Arc::clone(&snapshot),
                        block: Arc::clone(&block),
                        settings: Arc::clone(&settings),
                        tx: Arc::clone(&tx_arc),
                        system_fee: 100_000_000,
                    };
                    let mut engine = ApplicationEngine::new_with_shared_block(
                        TriggerType::Application,
                        Some(tx_arc),
                        snapshot,
                        Some(Arc::clone(&block)),
                        Arc::clone(&settings),
                        100_000_000,
                        None,
                        crate::default_native_services(),
                    )
                    .expect("engine");
                    let req = ExecutionRequest::new(ExecutionMode::Verify)
                        .with_relaxed_transfer(Some(&params))
                        .with_script(Some(&script))
                        .with_deferred_script(Some(&script))
                        .with_canonical_source(Some(&source));
                    let report = execute_application_script(&mut engine, &req);
                    assert!(
                        report.verification_error.is_none(),
                        "{label} tail={tail:?} data={data_kind} amt={amount} diverged: {:?}",
                        report.verification_error
                    );
                    assert!(
                        report.strategy.is_direct(),
                        "{label} tail={tail:?} data={data_kind} amt={amount} should use direct dispatch"
                    );
                }
            }
        }
    }

    #[test]
    fn zero_vm_neo_transfer_matches_canonical_across_edge_cases() {
        use crate::application_engine::execution_strategy::{
            CanonicalVerificationSource, ExecutionMode, ExecutionRequest,
            execute_application_script,
        };
        use crate::native::NeoToken;

        struct LocalVerifySource {
            snapshot: Arc<PersistenceDataCache>,
            block: Arc<Block>,
            settings: Arc<ProtocolSettings>,
            tx: Arc<dyn Verifiable>,
            system_fee: i64,
        }

        impl CanonicalVerificationSource for LocalVerifySource {
            fn execute_canonical(
                &self,
                script: &[u8],
            ) -> std::result::Result<ApplicationEngine, String> {
                let mut engine = ApplicationEngine::new_with_shared_block(
                    TriggerType::Application,
                    Some(Arc::clone(&self.tx)),
                    Arc::new(self.snapshot.fork_isolated()),
                    Some(Arc::clone(&self.block)),
                    Arc::clone(&self.settings),
                    self.system_fee,
                    None,
                    crate::default_native_services(),
                )
                .map_err(|e| e.to_string())?;
                engine
                    .load_script(script.to_vec(), CallFlags::ALL, None)
                    .map_err(|e| e.to_string())?;
                engine.execute_allow_fault();
                Ok(engine)
            }
        }

        let settings = Arc::new(ProtocolSettings::testnet());
        let sender = UInt160::from_bytes(&[0x31; 20]).expect("sender");
        let recipient = UInt160::from_bytes(&[0x32; 20]).expect("recipient");
        let contract_hash = NeoToken::contract_hash();
        let mut header = neo_protocol::payloads::Header::new();
        header.set_index(10);
        header.set_prev_hash(UInt256::zero());
        header.set_next_consensus(UInt160::zero());
        header.set_timestamp(10_000);
        header.witness = Witness::new();
        let block = Arc::new(neo_protocol::payloads::Block {
            header,
            transactions: Vec::new(),
        });

        let candidate_pk = settings.standby_committee[0].clone();
        let value = neo_vm::StackValue::Struct(vec![
            neo_vm::StackValue::Boolean(true),
            neo_vm::StackValue::BigInteger(1_000i64.to_le_bytes().to_vec()),
        ]);
        let candidate_bytes =
            crate::native::helpers::serialize_stack_value_native(&value).expect("encode candidate");

        for tail in [
            TransferTail::None,
            TransferTail::Ret,
            TransferTail::Assert,
            TransferTail::AssertRet,
        ] {
            for (case_label, to, amount, with_vote) in [
                ("zero", recipient, 0i64, false),
                ("self", sender, 50i64, true),
                ("normal_vote_bonus", recipient, 200i64, true),
                ("insufficient_fallback", recipient, 5_000i64, false),
            ] {
                let snapshot = Arc::new(PersistenceDataCache::new(false));
                let s_key = neo_storage::StorageKey::create_with_uint160(
                    NeoToken::ID,
                    crate::native::fungible_token::PREFIX_ACCOUNT,
                    &sender,
                );
                let vote_field = if with_vote {
                    neo_vm::StackValue::ByteString(candidate_pk.as_bytes().to_vec())
                } else {
                    neo_vm::StackValue::Null
                };
                let value = neo_vm::StackValue::Struct(vec![
                    neo_vm::StackValue::BigInteger(1_000i64.to_le_bytes().to_vec()),
                    neo_vm::StackValue::Integer(1),
                    vote_field,
                    neo_vm::StackValue::BigInteger(vec![]),
                ]);
                let bytes = crate::native::helpers::serialize_stack_value_native(&value)
                    .expect("encode neo account");
                snapshot.add(s_key, neo_storage::StorageItem::from_bytes(bytes));
                if with_vote {
                    let cand_key = neo_storage::StorageKey::create_with_bytes(
                        NeoToken::ID,
                        33,
                        candidate_pk.as_bytes(),
                    );
                    snapshot.add(
                        cand_key,
                        neo_storage::StorageItem::from_bytes(candidate_bytes.clone()),
                    );
                    let voters_key = neo_storage::StorageKey::create(NeoToken::ID, 1);
                    snapshot.add(
                        voters_key,
                        neo_storage::StorageItem::from_bytes(1_000i64.to_le_bytes().to_vec()),
                    );
                }
                let (ts_key, ts_item) = GasToken::encode_total_supply_entry_i128(0);
                snapshot.add(ts_key, ts_item);
                let gas_per_block_key = neo_storage::StorageKey::create_with_bytes(
                    NeoToken::ID,
                    29,
                    &0u32.to_be_bytes(),
                );
                snapshot.add(
                    gas_per_block_key,
                    neo_storage::StorageItem::from_bytes(500_000_000i64.to_le_bytes().to_vec()),
                );

                let script = build_relaxed_script(0, &sender, &to, amount, &contract_hash, tail);
                let params =
                    Nep17Parser::parse_relaxed_transfer_script(&script).expect("parse relaxed");
                let mut tx = Transaction::new();
                tx.set_system_fee(100_000_000);
                tx.set_valid_until_block(100);
                tx.set_signers(vec![Signer::new(sender, WitnessScope::CALLED_BY_ENTRY)]);
                tx.set_witnesses(vec![Witness::new()]);
                tx.set_script(script.clone());
                let tx_arc: Arc<dyn Verifiable> = Arc::new(tx);

                let source = LocalVerifySource {
                    snapshot: Arc::clone(&snapshot),
                    block: Arc::clone(&block),
                    settings: Arc::clone(&settings),
                    tx: Arc::clone(&tx_arc),
                    system_fee: 100_000_000,
                };
                let mut engine = ApplicationEngine::new_with_shared_block(
                    TriggerType::Application,
                    Some(tx_arc),
                    snapshot,
                    Some(Arc::clone(&block)),
                    Arc::clone(&settings),
                    100_000_000,
                    None,
                    crate::default_native_services(),
                )
                .expect("engine");
                let req = ExecutionRequest::new(ExecutionMode::Verify)
                    .with_relaxed_transfer(Some(&params))
                    .with_script(Some(&script))
                    .with_deferred_script(Some(&script))
                    .with_canonical_source(Some(&source));
                let report = execute_application_script(&mut engine, &req);
                assert!(
                    report.verification_error.is_none(),
                    "neo zero-vm {case_label} tail={tail:?} diverged: {:?}",
                    report.verification_error
                );
                assert!(report.strategy.is_direct());
                if case_label != "insufficient_fallback" {
                    assert!(
                        engine.vm_engine.engine().invocation_stack().is_empty(),
                        "neo zero-vm {case_label} tail={tail:?} should not push VM frames"
                    );
                    assert_eq!(engine.get_invocation_counter(&contract_hash), 1);
                    assert_eq!(report.state, VMState::HALT);
                }
            }
        }
    }
}
