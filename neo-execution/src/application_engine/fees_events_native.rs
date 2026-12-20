use super::*;
use parking_lot::Mutex;
use std::cmp::Ordering as CmpOrdering;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Default)]
struct NativeOnPersistPerfStats {
    blocks: AtomicU64,
    total_ns_by_contract: Mutex<HashMap<String, u64>>,
}
fn native_on_persist_perf_stats() -> &'static NativeOnPersistPerfStats {
    static STATS: OnceLock<NativeOnPersistPerfStats> = OnceLock::new();
    STATS.get_or_init(NativeOnPersistPerfStats::default)
}
fn native_on_persist_perf_enabled() -> bool {
    crate::env_flags::persist_profile_enabled()
}
pub(super) fn native_fee_cache_enabled() -> bool {
    crate::env_flags::native_fee_cache_enabled()
}
fn duration_to_u64_ns(duration: std::time::Duration) -> u64 {
    duration.as_nanos().min(u128::from(u64::MAX)) as u64
}
/// Validated and fee-charged handle for invoking a native contract method.
pub(super) struct PreparedNativeCall {
    pub(super) native: Arc<dyn NativeContract>,
    pub(super) contract_hash: UInt160,
    pub(super) method: Arc<NativeMethod>,
    pub(super) nullable: bool,
    changes_policy_fees: bool,
    changes_fee_whitelist: bool,
    changes_blocked_accounts: bool,
}

impl ApplicationEngine {
    /// Adds a runtime fee (in datoshi) to the engine's consumed fee counters.
    pub fn add_runtime_fee(&mut self, fee: u64) -> Result<()> {
        self.add_fee_datoshi(
            i64::try_from(fee)
                .map_err(|_| Error::invalid_operation("Fee does not fit into i64"))?,
        )
    }
    /// Adds datoshis to `FeeConsumed` / `GasConsumed`.
    pub(crate) fn add_fee_datoshi(&mut self, datoshi: i64) -> Result<()> {
        let femto_gas =
            i128::from(datoshi) * i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        self.add_femto_gas_i128(femto_gas, true)
    }
    /// Adds datoshis that are payable even when the caller is whitelisted.
    ///
    /// Mirrors the whitelist-fee path in C# `LoadContract`:
    /// `AddFemtoGas(fixedFee * OpcodePriceMultiplier, true, respectWhitelist: false)`.
    pub(crate) fn add_fee_datoshi_exempt(&mut self, datoshi: i64) -> Result<()> {
        let femto_gas =
            i128::from(datoshi) * i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        self.add_femto_gas_i128(femto_gas, false)
    }
    /// Adds picoGAS to `FeeConsumed` / `GasConsumed`.
    ///
    /// C# `ApplicationEngine.AddFee(gas)` is `AddFemtoGas(gas * OpcodePriceMultiplier)`;
    /// the counters are tracked in femtoGAS so the dynamic (post-`HF_Huyao`)
    /// prices keep their sub-picoGAS resolution.
    fn add_fee_pico_i128(&mut self, pico_gas: i128) -> Result<()> {
        let femto_gas = pico_gas
            .checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER))
            .ok_or_else(|| Error::invalid_operation("Fee multiplication overflow"))?;
        self.add_femto_gas_i128(femto_gas, true)
    }
    /// Adds femtoGAS to `FeeConsumed` / `GasConsumed`.
    ///
    /// Matches neo v3.11.2 `ApplicationEngine.AddFemtoGas`: negative charges are
    /// rejected, a whitelisted execution pays nothing (unless the caller opts
    /// out, as the whitelist fixed fee does), and exceeding the fee amount is an
    /// out-of-gas error.
    #[inline]
    pub(crate) fn add_femto_gas(&mut self, femto_gas: i64, respect_whitelist: bool) -> Result<()> {
        self.add_femto_gas_i128(i128::from(femto_gas), respect_whitelist)
    }

    #[inline]
    pub(crate) fn add_femto_gas_i128(
        &mut self,
        femto_gas: i128,
        respect_whitelist: bool,
    ) -> Result<()> {
        if femto_gas < 0 {
            return Err(Error::invalid_operation(
                "Negative gas fee is not allowed".to_string(),
            ));
        }
        if respect_whitelist && self.whitelisted {
            return Ok(());
        }
        let total = self
            .fee_consumed
            .checked_add(femto_gas)
            .ok_or_else(|| Error::invalid_operation("Fee addition overflow"))?;
        self.fee_consumed = total;
        self.gas_consumed = total;
        if Self::block_tracing_enabled()
            && self.fee_amount.saturating_sub(total)
                < 1_000_000 * i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER)
        {
            self.trace_low_gas_if_enabled(femto_gas, total);
        }
        if self.fee_consumed > self.fee_amount {
            let scale = (FEE_FACTOR * OPCODE_PRICE_MULTIPLIER) as u128;
            let required = (self.fee_consumed.max(0) as u128)
                .div_ceil(scale)
                .min(u128::from(u64::MAX)) as u64;
            let available =
                ((self.fee_amount.max(0) as u128) / scale).min(u128::from(u64::MAX)) as u64;
            return Err(Error::insufficient_gas(required, available));
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn trace_low_gas_if_enabled(&self, femto_gas: i128, total: i128) {
        if !Self::should_trace_block(self.current_block_index()) {
            return;
        }
        let (ip, opcode) = self
            .vm_engine
            .try_engine()
            .and_then(|vm| vm.current_context())
            .map(|context| {
                (
                    context.instruction_pointer(),
                    context
                        .current_instruction()
                        .ok()
                        .map(|instruction| instruction.opcode()),
                )
            })
            .unzip();
        eprintln!(
            "TRACE fee block={} ip={ip:?} opcode={opcode:?} added_femto={femto_gas} total_femto={total} remaining_femto={}",
            self.current_block_index(),
            self.fee_amount.saturating_sub(total),
        );
    }

    /// Reads the current context's whitelist flag into `self.whitelisted`.
    ///
    /// Mirrors C# `_whitelisted = CurrentContext?.GetState<ExecutionContextState>()?.WhiteListed ?? false`,
    /// which runs before every instruction. The per-context cache keeps that
    /// capture free of state-map lookups on the instruction hot path.
    #[inline]
    pub(super) fn capture_whitelisted(&mut self) {
        self.whitelisted = Self::refresh_fee_whitelist_fields(
            &mut self.fee_whitelist_context,
            &mut self.fee_whitelist_flag,
            self.vm_engine.engine(),
        );
    }

    #[inline]
    pub(super) fn capture_whitelisted_for_engine(&mut self, engine: &ExecutionEngine) {
        self.whitelisted = Self::refresh_fee_whitelist_fields(
            &mut self.fee_whitelist_context,
            &mut self.fee_whitelist_flag,
            engine,
        );
    }

    /// Drops the cached whitelist flag. The next capture reads it again.
    #[inline]
    pub(super) fn invalidate_fee_whitelist(&mut self) {
        self.fee_whitelist_context = 0;
    }

    /// Reads the current context's whitelist flag and remembers it.
    #[inline]
    fn refresh_fee_whitelist_fields(
        fee_whitelist_context: &mut u64,
        fee_whitelist_flag: &mut bool,
        engine: &ExecutionEngine,
    ) -> bool {
        let Some(context) = engine.current_context() else {
            *fee_whitelist_context = 0;
            return false;
        };
        let id = context.context_id();
        if *fee_whitelist_context == id {
            return *fee_whitelist_flag;
        }
        let flag = context
            .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new)
            .lock()
            .whitelisted;
        *fee_whitelist_context = id;
        *fee_whitelist_flag = flag;
        flag
    }

    /// Adds a fee expressed in execution units.
    ///
    /// C# formula: `AddFee(ExecFeeFactor * feeUnits)` where `ExecFeeFactor` is
    /// already in picoGAS (300,000 = 30 * 10,000).  So the result is
    /// `feeUnits * 300,000 picoGAS = feeUnits * 30 datoshi`.
    #[inline]
    pub(crate) fn add_cpu_fee(&mut self, fee_units: i64) -> Result<()> {
        if fee_units < 0 {
            return Err(Error::invalid_operation(
                "Negative cpu fee is not allowed".to_string(),
            ));
        }
        if fee_units == 0 {
            return Ok(());
        }
        let pico_gas = i128::from(fee_units) * i128::from(self.exec_fee_factor);
        self.add_fee_pico_i128(pico_gas)
    }
    /// Charges an execution fee expressed directly in datoshi.
    pub fn charge_execution_fee(&mut self, fee: u64) -> Result<()> {
        self.add_runtime_fee(fee)
    }
    /// Emits a notification event.
    pub fn notify(&mut self, event_name: String, state: Vec<u8>) -> Result<()> {
        if let (Some(container), Some(contract_hash)) =
            (self.script_container.as_ref(), self.current_script_hash)
        {
            let event = NotifyEventArgs::new(
                Arc::clone(container),
                contract_hash,
                event_name,
                vec![StackItem::from_byte_string(state)],
            );
            self.emit_notify_event(event);
        }
        Ok(())
    }
    /// Emits a log event.
    pub fn log(&mut self, message: String) -> Result<()> {
        if let Some(contract_hash) = self.current_script_hash {
            let log_event = LogEventArgs::new_with_optional_container(
                self.script_container.clone(),
                contract_hash,
                message,
            );
            self.emit_log_event(log_event);
        }
        Ok(())
    }
    /// Emits an event.
    pub fn emit_event(&mut self, event_name: &str, args: Vec<Vec<u8>>) -> Result<()> {
        // 1. Validate event name length (must not exceed HASH_SIZE bytes)
        if event_name.len() > HASH_SIZE {
            return Err(Error::invalid_operation("Event name too long"));
        }
        // 2. Validate arguments count (must not exceed 16 arguments)
        if args.len() > 16 {
            return Err(Error::invalid_operation("Too many arguments"));
        }
        // 3. Get current contract hash
        let Some(contract_hash) = self.current_script_hash else {
            return Err(Error::invalid_operation("No current contract"));
        };
        let Some(container) = &self.script_container else {
            return Err(Error::invalid_operation(
                "Cannot emit event without a script container".to_string(),
            ));
        };
        let state_items = args
            .into_iter()
            .map(StackItem::from_byte_string)
            .collect::<Vec<_>>();
        let notification = NotifyEventArgs::new(
            Arc::clone(container),
            contract_hash,
            event_name.to_string(),
            state_items.clone(),
        );
        self.emit_notify_event(notification);
        Ok(())
    }
    /// Gets the calling script hash.
    pub fn calling_script_hash(&self) -> UInt160 {
        self.calling_script_hash.unwrap_or_else(UInt160::zero)
    }
    /// Checks if enough gas is available for an operation.
    pub fn check_gas(&self, required_gas: i64) -> Result<()> {
        let required_femto =
            i128::from(required_gas) * i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        let total_gas = self
            .gas_consumed
            .checked_add(required_femto)
            .ok_or_else(|| Error::invalid_operation("Gas consumption overflow"))?;
        if total_gas > self.fee_amount {
            return Err(Error::invalid_operation("Out of gas"));
        }
        Ok(())
    }
    pub(crate) fn invalidate_native_fee_cache(&mut self) {
        self.native_fee_cache_dirty = true;
        self.native_fee_whitelist.clear();
        self.native_contract_cache.lock().invalidate_fee_whitelist();
    }

    /// Invalidates cached PolicyContract fee-whitelist decisions for this engine
    /// and the shared block cache.
    pub fn invalidate_fee_whitelist_cache(&mut self) {
        self.invalidate_native_fee_cache();
    }

    /// Invalidates cached PolicyContract blocked-account decisions for this engine
    /// and the shared block cache.
    pub fn invalidate_blocked_account_cache(&mut self) {
        self.native_fee_cache_dirty = true;
        self.native_blocked_accounts.clear();
        self.native_contract_cache
            .lock()
            .invalidate_blocked_accounts();
    }

    #[inline]
    pub(super) fn record_rw_blocked_account_read(&self, account: &UInt160, blocked: bool) {
        if !self.rw_set_tracking.load(Ordering::Relaxed) {
            return;
        }
        const PREFIX_BLOCKED_ACCOUNT: u8 = 15;
        let mut suffix = [0u8; 1 + 20];
        suffix[0] = PREFIX_BLOCKED_ACCOUNT;
        suffix[1..].copy_from_slice(&account.as_bytes());
        self.record_rw_storage_read(self.policy_contract_id, &suffix, blocked);
    }

    #[inline]
    pub(super) fn record_rw_whitelist_read(&self, contract_hash: &UInt160) {
        if !self.rw_set_tracking.load(Ordering::Relaxed) {
            return;
        }
        const PREFIX_CONTRACT: u8 = 8;
        const PREFIX_WHITELISTED_FEE_CONTRACTS: u8 = 16;
        let mut contract_suffix = [0u8; 1 + 20];
        contract_suffix[0] = PREFIX_CONTRACT;
        contract_suffix[1..].copy_from_slice(&contract_hash.as_bytes());
        self.record_rw_storage_read(Self::CONTRACT_MANAGEMENT_ID, &contract_suffix, true);

        let mut whitelist_prefix = [0u8; 1 + 20];
        whitelist_prefix[0] = PREFIX_WHITELISTED_FEE_CONTRACTS;
        whitelist_prefix[1..].copy_from_slice(&contract_hash.as_bytes());
        self.record_rw_prefix_read(self.policy_contract_id, &whitelist_prefix);
    }

    #[inline]
    pub(super) fn record_rw_contract_presence_read(&self, hash: &UInt160, exists: bool) {
        if !self.rw_set_tracking.load(Ordering::Relaxed) {
            return;
        }
        const PREFIX_CONTRACT: u8 = 8;
        let mut suffix = [0u8; 1 + 20];
        suffix[0] = PREFIX_CONTRACT;
        suffix[1..].copy_from_slice(&hash.as_bytes());
        self.record_rw_storage_read(Self::CONTRACT_MANAGEMENT_ID, &suffix, exists);
    }

    /// Checks whether `hash` is a deployed contract, consulting the shared
    /// `contract_presence` cache when `ContractManagement` (`-1`) has no pending
    /// writes, and recording the exact storage key in `RwSetTracker` on cache hits.
    pub fn is_deployed_contract_cached(&self, hash: &UInt160) -> Result<bool> {
        let can_cache = !self.native_fee_cache_dirty
            && self.snapshot_cache.has_backing_store()
            && !self
                .snapshot_cache
                .has_pending_contract_writes(Self::CONTRACT_MANAGEMENT_ID);
        if can_cache && let Some(exists) = self.native_contract_cache.lock().contract_presence(hash)
        {
            self.record_rw_contract_presence_read(hash, exists);
            return Ok(exists);
        }
        let exists = self
            .native_state_reader
            .contract(self.snapshot_cache.as_ref(), hash)?
            .is_some();
        if can_cache {
            self.native_contract_cache
                .lock()
                .cache_contract_presence(*hash, exists);
        }
        Ok(exists)
    }

    pub(super) fn is_account_blocked_cached(&mut self, account: &UInt160) -> Result<bool> {
        if !native_fee_cache_enabled() {
            return self
                .native_state_reader
                .is_blocked(self.snapshot_cache.as_ref(), account);
        }
        let can_use_shared = !self.native_fee_cache_dirty
            && self.snapshot_cache.has_backing_store()
            && !self
                .snapshot_cache
                .has_pending_contract_writes(self.policy_contract_id);
        if !can_use_shared {
            if let Some(&blocked) = self.native_blocked_accounts.get(account) {
                self.record_rw_blocked_account_read(account, blocked);
                return Ok(blocked);
            }
        } else if let Some(blocked) = self.native_contract_cache.lock().blocked_account(account) {
            self.record_rw_blocked_account_read(account, blocked);
            return Ok(blocked);
        }
        let blocked = self
            .native_state_reader
            .is_blocked(self.snapshot_cache.as_ref(), account)?;
        if !can_use_shared {
            self.native_blocked_accounts.insert(*account, blocked);
        } else {
            self.native_contract_cache
                .lock()
                .cache_blocked_account(*account, blocked);
        }
        Ok(blocked)
    }

    pub(super) fn whitelisted_native_fee(
        &mut self,
        contract_hash: UInt160,
        method: &str,
        argument_count: usize,
    ) -> Result<Option<i64>> {
        let parameter_count = argument_count as u32;
        if !native_fee_cache_enabled() {
            return self.native_state_reader.whitelisted_fee(
                self.snapshot_cache.as_ref(),
                &contract_hash,
                method,
                parameter_count,
            );
        }
        let can_use_shared = !self.native_fee_cache_dirty
            && self.snapshot_cache.has_backing_store()
            && !self
                .snapshot_cache
                .has_pending_contract_writes(self.policy_contract_id)
            && !self
                .snapshot_cache
                .has_pending_contract_writes(Self::CONTRACT_MANAGEMENT_ID);
        if !can_use_shared {
            if let Some(cached) = self
                .native_fee_whitelist
                .get(&(contract_hash, parameter_count))
                .and_then(|methods| methods.get(method))
                .copied()
            {
                self.record_rw_whitelist_read(&contract_hash);
                return Ok(cached);
            }
        } else if let Some(cached) = self.native_contract_cache.lock().whitelisted_fee(
            contract_hash,
            method,
            parameter_count,
        ) {
            self.record_rw_whitelist_read(&contract_hash);
            return Ok(cached);
        }
        let fee = self.native_state_reader.whitelisted_fee(
            self.snapshot_cache.as_ref(),
            &contract_hash,
            method,
            parameter_count,
        )?;
        if !can_use_shared {
            self.native_fee_whitelist
                .entry((contract_hash, parameter_count))
                .or_default()
                .insert(method.to_owned(), fee);
        } else {
            self.native_contract_cache.lock().cache_whitelisted_fee(
                contract_hash,
                method,
                parameter_count,
                fee,
            );
        }
        Ok(fee)
    }

    /// Returns whether the named native method declares a nullable result.
    ///
    /// C# native methods can return nullable values (e.g. `BigInteger?`); the
    /// ABI keeps the underlying type, so the null-ness has to travel with the
    /// method metadata instead.
    pub fn native_method_nullable(
        &self,
        contract_hash: &UInt160,
        method: &str,
        parameter_count: usize,
    ) -> bool {
        self.native_registry
            .get(contract_hash)
            .is_some_and(|native| {
                native.methods().iter().any(|entry| {
                    entry.name == method
                        && entry.parameters.len() == parameter_count
                        && entry.nullable
                })
            })
    }

    /// Calls a native contract method.
    pub fn call_native_contract(
        &mut self,
        contract_hash: UInt160,
        method: &str,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let profiler = self.profiler.clone();
        let started = profiler.as_ref().map(|_| Instant::now());
        let argument_count = profiler.as_ref().map(|_| args.len());
        let result = self.call_native_contract_inner(contract_hash, method, args);
        if let (Some(profiler), Some(started), Some(argument_count)) =
            (profiler, started, argument_count)
        {
            profiler.record_contract_call(contract_hash, method, argument_count, started.elapsed());
        }
        result
    }

    fn call_native_contract_inner(
        &mut self,
        contract_hash: UInt160,
        method: &str,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let prepared = self.prepare_native_contract_call(contract_hash, method, args.len())?;
        self.invoke_prepared_native_contract(prepared, args)
    }

    /// Validates native contract existence, activation height, `CallFlags`, and
    /// charges upfront `CpuFee`/`StorageFee` (respecting `HF_Faun` whitelist).
    ///
    /// Matches C# `NativeContract.Invoke` ordering: authorization and fee charging
    /// execute BEFORE `ApplicationEngine.Convert` marshals stack arguments.
    pub(super) fn prepare_native_contract_call_with_vm(
        &mut self,
        vm: &ExecutionEngine,
        contract_hash: UInt160,
        method: &str,
        arg_count: usize,
    ) -> Result<PreparedNativeCall> {
        self.refresh_context_tracking_with_vm(vm)?;
        self.prepare_native_contract_call_inner(contract_hash, method, arg_count)
    }

    pub(super) fn prepare_native_contract_call(
        &mut self,
        contract_hash: UInt160,
        method: &str,
        arg_count: usize,
    ) -> Result<PreparedNativeCall> {
        self.refresh_context_tracking()?;
        self.prepare_native_contract_call_inner(contract_hash, method, arg_count)
    }

    fn prepare_native_contract_call_inner(
        &mut self,
        contract_hash: UInt160,
        method_ref: &str,
        arg_count: usize,
    ) -> Result<PreparedNativeCall> {
        let native = self
            .native_registry
            .get(&contract_hash)
            .ok_or_else(|| Error::not_found(contract_hash.to_string()))?;
        let block_height = self.persisting_index();
        if !native.is_active_with(&|hf, h| self.is_hardfork_enabled_at(hf, h), block_height) {
            return Err(Error::invalid_operation(format!(
                "Native contract {} is not active at height {block_height}",
                native.name()
            )));
        }
        let faun_enabled = self.is_hardfork_enabled(Hardfork::HfFaun);
        let check_shared_fee_cache = faun_enabled
            && native_fee_cache_enabled()
            && !self.native_fee_cache_dirty
            && self.snapshot_cache.has_backing_store()
            && !self
                .snapshot_cache
                .has_pending_contract_writes(self.policy_contract_id)
            && !self
                .snapshot_cache
                .has_pending_contract_writes(Self::CONTRACT_MANAGEMENT_ID);
        let cache_arc = self.native_contract_cache();
        let (method_meta, cached_whitelist) = {
            let mut cache = cache_arc.lock();
            let meta = cache.get_or_build(native.as_ref()).get_method_shared_with(
                method_ref,
                arg_count,
                |hf, h| self.is_hardfork_enabled_at(hf, h),
                block_height,
            )?;
            let whitelisted = if check_shared_fee_cache && meta.is_some() {
                cache.whitelisted_fee(contract_hash, method_ref, arg_count as u32)
            } else {
                None
            };
            (meta, whitelisted)
        };
        let method_meta = method_meta.ok_or_else(|| {
            Error::invalid_operation(format!(
                "Method '{method_ref}({arg_count})' not found in native contract {} at height {block_height}",
                native.name()
            ))
        })?;
        let required_flags =
            CallFlags::from_bits(method_meta.required_call_flags).ok_or_else(|| {
                Error::invalid_operation(format!(
                    "Method '{method_ref}' in native contract {} specifies invalid call flags",
                    native.name()
                ))
            })?;
        if !self.call_flags.contains(required_flags) {
            return Err(Error::invalid_operation(format!(
                "Call flags {:?} do not satisfy required permissions {required_flags:?} for {method_ref}",
                self.call_flags
            )));
        }
        let is_whitelisted = if !faun_enabled {
            false
        } else if let Some(fee) = cached_whitelist {
            self.record_rw_whitelist_read(&contract_hash);
            fee.is_some()
        } else {
            self.whitelisted_native_fee(contract_hash, method_ref, arg_count)?
                .is_some()
        };
        if Self::should_trace_block(block_height)
            && self.fee_amount.saturating_sub(self.fee_consumed)
                < 1_000_000 * i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER)
        {
            eprintln!(
                "TRACE native block={block_height} contract={} hash={contract_hash} method={method_ref} cpu_fee={} storage_fee={} consumed_femto={} remaining_femto={} whitelisted={is_whitelisted}",
                native.name(),
                method_meta.cpu_fee,
                method_meta.storage_fee,
                self.fee_consumed,
                self.fee_amount.saturating_sub(self.fee_consumed),
            );
        }
        if !is_whitelisted {
            // Charge native contract fees upfront as ONE AddFee, exactly like C#
            // `NativeContract.Invoke`:
            //   AddFee(CpuFee * ExecFeePicoFactor + StorageFee * StoragePrice * FeeFactor, false)
            // Charging CPU and storage separately is equivalent on success but not
            // on out-of-gas: C# records both parts in `FeeConsumed` before faulting,
            // so a split charge under-reports `gasconsumed` for faulted executions.
            if method_meta.cpu_fee != 0 || method_meta.storage_fee != 0 {
                if method_meta.cpu_fee < 0 || method_meta.storage_fee < 0 {
                    return Err(Error::invalid_operation(
                        "Negative native fee is not allowed",
                    ));
                }
                let cpu_pico = i128::from(method_meta.cpu_fee) * i128::from(self.exec_fee_factor);
                let storage_pico = i128::from(method_meta.storage_fee)
                    .checked_mul(i128::from(self.storage_price))
                    .and_then(|v| v.checked_mul(i128::from(FEE_FACTOR)))
                    .ok_or_else(|| Error::invalid_operation("Native storage fee overflow"))?;
                let total_pico = cpu_pico
                    .checked_add(storage_pico)
                    .ok_or_else(|| Error::invalid_operation("Native fee overflow"))?;
                self.add_fee_pico_i128(total_pico)?;
            }
        }
        let changes_policy_fees = contract_hash == self.policy_hash
            && matches!(method_ref, "setExecFeeFactor" | "setStoragePrice");
        let changes_fee_whitelist = contract_hash == self.policy_hash
            && matches!(
                method_ref,
                "setWhitelistFeeContract" | "removeWhitelistFeeContract"
            );
        let changes_blocked_accounts = contract_hash == self.policy_hash
            && matches!(method_ref, "blockAccount" | "unblockAccount");
        let nullable = method_meta.nullable;
        Ok(PreparedNativeCall {
            native,
            contract_hash,
            method: method_meta,
            nullable,
            changes_policy_fees,
            changes_fee_whitelist,
            changes_blocked_accounts,
        })
    }

    pub(super) fn invoke_prepared_native_contract(
        &mut self,
        prepared: PreparedNativeCall,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        self.invoke_prepared_native_contract_inner(prepared, None, args)
    }

    pub(super) fn invoke_prepared_native_contract_with_vm(
        &mut self,
        vm: &mut ExecutionEngine,
        prepared: PreparedNativeCall,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        self.invoke_prepared_native_contract_inner(prepared, Some(vm), args)
    }

    fn invalidate_native_policy_caches(
        &mut self,
        changes_fee_whitelist: bool,
        changes_blocked_accounts: bool,
        changes_policy_fees: bool,
    ) {
        if changes_fee_whitelist {
            self.invalidate_native_fee_cache();
        } else if changes_blocked_accounts {
            self.invalidate_blocked_account_cache();
        } else if changes_policy_fees {
            self.native_contract_cache.lock().invalidate_policy_fees();
        }
    }

    fn invoke_prepared_native_contract_inner(
        &mut self,
        prepared: PreparedNativeCall,
        vm: Option<&mut ExecutionEngine>,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let PreparedNativeCall {
            native,
            contract_hash,
            method,
            nullable: _,
            changes_policy_fees,
            changes_fee_whitelist,
            changes_blocked_accounts,
        } = prepared;
        self.invalidate_native_policy_caches(
            changes_fee_whitelist,
            changes_blocked_accounts,
            changes_policy_fees,
        );
        let method_name = method.name.as_str();
        let invoke_res = match vm {
            Some(vm) => native.invoke_with_vm(self, vm, method_name, args),
            None => native.invoke(self, method_name, args),
        };
        let result = match invoke_res {
            // C# v3.11.2: `UnknownHardforkException` propagates with its own
            // message (`Blockchain.Persist` rethrows it), so the error is not
            // wrapped in the dispatch text and the flag is engine-typed —
            // contract `THROW` text can never trigger the halt. Other native
            // failures keep the dispatch wrapper.
            Err(err) if err.is_unknown_hardfork() => {
                let Error::UnknownHardfork { hardfork_name } = &err else {
                    unreachable!("is_unknown_hardfork");
                };
                self.mark_unknown_hardfork_fault(hardfork_name);
                Err(err)
            }
            Err(err) => Err(Error::native_contract(format!(
                "{}({contract_hash}) method `{method_name}` failed: {err}",
                native.name()
            ))),
            Ok(value) => Ok(value),
        };
        self.invalidate_native_policy_caches(
            changes_fee_whitelist,
            changes_blocked_accounts,
            changes_policy_fees,
        );
        result
    }

    pub(super) fn try_invoke_prepared_native_stack_items_with_vm(
        &mut self,
        vm: &mut ExecutionEngine,
        prepared: &PreparedNativeCall,
        args: &[StackItem],
        huyao_enabled: bool,
    ) -> Option<Result<StackItem>> {
        // Pre-invalidate before invoking so any policy mutation helper reading
        // cached fees/whitelists/blocked accounts sees authoritative storage,
        // matching the byte-marshaled path.
        self.invalidate_native_policy_caches(
            prepared.changes_fee_whitelist,
            prepared.changes_blocked_accounts,
            prepared.changes_policy_fees,
        );
        let method_name = prepared.method.name.as_str();
        let result = prepared.native.try_invoke_stack_items_with_vm(
            self,
            vm,
            method_name,
            args,
            huyao_enabled,
        );
        let result = result?;
        self.invalidate_native_policy_caches(
            prepared.changes_fee_whitelist,
            prepared.changes_blocked_accounts,
            prepared.changes_policy_fees,
        );
        Some(match result {
            Err(err) if err.is_unknown_hardfork() => {
                let Error::UnknownHardfork { hardfork_name } = &err else {
                    unreachable!("is_unknown_hardfork");
                };
                self.mark_unknown_hardfork_fault(hardfork_name);
                Err(err)
            }
            Err(err) => Err(Error::native_contract(format!(
                "{}({}) method `{method_name}` failed: {err}",
                prepared.native.name(),
                prepared.contract_hash
            ))),
            Ok(item) => Ok(item),
        })
    }
    /// Block height targeted by native `onPersist`/`postPersist`.
    fn native_persist_height(&self) -> u32 {
        self.persisting_block
            .as_ref()
            .map_or_else(|| self.current_block_index(), |block| block.header.index())
    }
    /// Runs `onPersist` for every active native contract
    /// (`System.Contract.NativeOnPersist`); only valid under the OnPersist trigger.
    pub fn native_on_persist(&mut self) -> Result<()> {
        if self.trigger != TriggerType::OnPersist {
            return Err(Error::invalid_operation(
                "System.Contract.NativeOnPersist is only valid during OnPersist".to_string(),
            ));
        }
        let block_height = self.native_persist_height();
        let (primary, contracts) = self.native_registry.snapshot_parts();
        let profiling = native_on_persist_perf_enabled();
        for contract in primary.iter().chain(contracts.values()) {
            if !contract.is_active_with(&|hf, h| self.is_hardfork_enabled_at(hf, h), block_height) {
                continue;
            }
            if profiling {
                let started = Instant::now();
                contract.on_persist(self)?;
                let elapsed_ns = duration_to_u64_ns(started.elapsed());
                let mut totals = native_on_persist_perf_stats().total_ns_by_contract.lock();
                let key = contract.name().to_string();
                let entry = totals.entry(key).or_insert(0);
                *entry = entry.saturating_add(elapsed_ns);
            } else {
                contract.on_persist(self)?;
            }
        }
        if profiling {
            let stats = native_on_persist_perf_stats();
            let blocks = stats.blocks.fetch_add(1, Ordering::Relaxed) + 1;
            if blocks.is_multiple_of(1000) {
                let blocks_f = blocks as f64;
                let mut top = {
                    let totals = stats.total_ns_by_contract.lock();
                    totals
                        .iter()
                        .map(|(name, ns)| (name.clone(), (*ns as f64) / blocks_f / 1_000_000.0))
                        .collect::<Vec<_>>()
                };
                top.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(CmpOrdering::Equal));
                let summary = top
                    .into_iter()
                    .take(8)
                    .map(|(name, avg_ms)| format!("{name}={avg_ms:.3}ms"))
                    .collect::<Vec<_>>()
                    .join(", ");
                eprintln!("native on-persist contract profile blocks={blocks} top={summary}");
            }
        }
        Ok(())
    }
    /// Runs `postPersist` for every active native contract
    /// (`System.Contract.NativePostPersist`); only valid under the PostPersist trigger.
    pub fn native_post_persist(&mut self) -> Result<()> {
        if self.trigger != TriggerType::PostPersist {
            return Err(Error::invalid_operation(
                "System.Contract.NativePostPersist is only valid during PostPersist".to_string(),
            ));
        }
        let block_height = self.native_persist_height();
        let (primary, contracts) = self.native_registry.snapshot_parts();
        for contract in primary.iter().chain(contracts.values()) {
            if !contract.is_active_with(&|hf, h| self.is_hardfork_enabled_at(hf, h), block_height) {
                continue;
            }
            contract.post_persist(self)?;
        }
        Ok(())
    }
    /// Consumes the given amount of GAS (in datoshi), failing if it exceeds
    /// the engine's configured fee amount.
    pub fn consume_gas(&mut self, gas: i64) -> Result<()> {
        if gas < 0 {
            return Err(Error::invalid_operation(
                "Negative gas consumption".to_string(),
            ));
        }
        let femto_gas =
            i128::from(gas) * i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        let Some(total) = self.fee_consumed.checked_add(femto_gas) else {
            return Err(Error::invalid_operation(
                "Gas addition overflow".to_string(),
            ));
        };
        if total > self.fee_amount {
            return Err(Error::invalid_operation("Out of gas"));
        }
        self.fee_consumed = total;
        self.gas_consumed = total;
        if let Some(vm) = self.vm_engine.try_engine_mut() {
            vm.add_gas_consumed(gas)
                .map_err(|e| Error::invalid_operation(e.to_string()))?;
        }
        self.update_vm_gas_counter(gas)?;
        Ok(())
    }
    /// Ensures gas usage stays within configured limits.
    fn update_vm_gas_counter(&mut self, _gas: i64) -> Result<()> {
        if self.gas_consumed > self.fee_amount {
            return Err(Error::invalid_operation(
                "VM exceeded gas limit during execution".to_string(),
            ));
        }
        Ok(())
    }
    /// Gets the script container (transaction or block).
    pub fn get_script_container(&self) -> Option<&Arc<dyn Verifiable>> {
        self.script_container.as_ref()
    }
    /// Returns `true` when the script container is a `Transaction` (even if `signers`
    /// is empty), matching C#'s `engine.ScriptContainer is Transaction`.
    pub fn has_transaction_container(&self) -> bool {
        self.script_container
            .as_ref()
            .is_some_and(|container| container.as_any().downcast_ref::<Transaction>().is_some())
    }
    /// Gets the transaction sender if the container is a transaction.
    /// This matches C# ApplicationEngine.GetTransactionSender exactly.
    pub fn get_transaction_sender(&self) -> Option<UInt160> {
        // 1. Check if we have a container
        let container = self.script_container.as_ref()?;
        // 2. Try to downcast to Transaction
        if let Some(transaction) = container.as_any().downcast_ref::<Transaction>() {
            // 3. Get the first signer's script hash (matches C# logic)
            if let Some(first_signer) = transaction.signers().first() {
                return Some(first_signer.account);
            }
        }
        // 4. Not a transaction or no signers
        None
    }
}

#[cfg(test)]
mod tests;
