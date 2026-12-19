use super::*;
impl ApplicationEngine {
    #[inline]
    fn invoke_syscall_entry(
        &mut self,
        engine: &mut ExecutionEngine,
        hash: u32,
        entry: HostInteropHandler,
    ) -> VmResult<()> {
        if !self.has_call_flags(entry.required_call_flags) {
            return Err(VmError::invalid_operation_msg(format!(
                "Missing required call flags: {:?}",
                entry.required_call_flags
            )));
        }
        // Since `HF_Huyao` the syscall price is an `InteropPriceAttribute`
        // coefficient in 1e-11 GAS charged directly as femtoGAS (C#
        // `AddFemtoGas(GetSysCallPrice(descriptor), false)` with the default
        // `respectWhitelist: true`); pre-Huyao engines keep the datoshi path.
        if let Some(huyao_price) = entry
            .huyao_price
            .filter(|_| self.is_hardfork_enabled(Hardfork::HfHuyao))
        {
            let femto_gas = huyao_price
                .checked_mul(i64::from(self.exec_fee_factor))
                .ok_or_else(|| VmError::invalid_operation_msg("Syscall price overflow"))?;
            self.add_femto_gas(femto_gas, true)
                .map_err(map_core_error_to_vm_error)?;
        } else if entry.price > 0 {
            self.add_cpu_fee(entry.price)
                .map_err(map_core_error_to_vm_error)?;
        }
        if let Some(profiler) = self.profiler.clone() {
            let started = std::time::Instant::now();
            let result = (entry.handler)(self, engine);
            profiler.record_syscall(hash, started.elapsed());
            result
        } else {
            (entry.handler)(self, engine)
        }
    }
}

impl InteropHost for ApplicationEngine {
    fn invoke_syscall(&mut self, engine: &mut ExecutionEngine, hash: u32) -> VmResult<()> {
        if let Some(entry) = self.interop_handlers.get(&hash).copied() {
            self.invoke_syscall_entry(engine, hash, entry)
        } else {
            Err(VmError::InteropService {
                service: format!("0x{hash:08x}"),
                error: "Interop handler not registered".to_string(),
            })
        }
    }

    #[inline]
    fn try_invoke_fast_syscall(
        &mut self,
        engine: &mut ExecutionEngine,
        hash: u32,
    ) -> Option<VmResult<()>> {
        let entry = self.interop_handlers.get(&hash).copied()?;
        Some(self.invoke_syscall_entry(engine, hash, entry))
    }
    fn on_context_loaded(
        &mut self,
        engine: &mut ExecutionEngine,
        context: &ExecutionContext,
    ) -> VmResult<()> {
        let stack = engine.invocation_stack();
        let is_internal_call =
            stack.len() >= 2 && stack[stack.len() - 2].shares_evaluation_stack_with(context);
        if !is_internal_call {
            self.invalidate_fee_whitelist();
            let state_arc = context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let call_flags = state_arc.lock().call_flags;
            engine.set_call_flags(call_flags);
        }
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            diagnostic.context_loaded(context);
        }
        self.sync_cached_vm_state(engine);
        Ok(())
    }

    #[inline]
    fn on_current_context_loaded(&mut self, engine: &mut ExecutionEngine) -> VmResult<()> {
        let new_call_flags = {
            let stack = engine.invocation_stack();
            let Some(context) = stack.last() else {
                self.sync_cached_vm_state(engine);
                return Ok(());
            };
            let is_internal_call =
                stack.len() >= 2 && stack[stack.len() - 2].shares_evaluation_stack_with(context);
            if is_internal_call {
                None
            } else {
                self.invalidate_fee_whitelist();
                let state_arc = context
                    .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
                let call_flags = state_arc.lock().call_flags;
                Some(call_flags)
            }
        };
        if let Some(call_flags) = new_call_flags {
            engine.set_call_flags(call_flags);
        }
        if let Some(diagnostic) = self.diagnostic.as_mut()
            && let Some(context) = engine.current_context()
        {
            diagnostic.context_loaded(context);
        }
        self.sync_cached_vm_state(engine);
        Ok(())
    }

    #[inline]
    fn prepare_fast_gas(&mut self, engine: &ExecutionEngine) -> Option<neo_vm::FastGasPlan> {
        if self.diagnostic.is_some()
            || self.profiler.is_some()
            || Self::block_tracing_enabled()
            || self.fee_consumed > self.fee_amount
        {
            return None;
        }
        self.capture_whitelisted_for_engine(engine);
        let opcode_femto = self.fast_opcode_femto_table()?;
        let remaining = self.fee_amount - self.fee_consumed;
        let budget_femto = if self.whitelisted || remaining >= i128::from(u64::MAX) {
            u64::MAX
        } else if remaining <= 0 {
            0
        } else {
            remaining as u64
        };
        Some(neo_vm::FastGasPlan {
            opcode_femto,
            budget_femto,
        })
    }

    #[inline]
    fn commit_fast_gas(&mut self, spent_femto: u64) {
        let delta = i128::from(spent_femto);
        self.fee_consumed += delta;
        self.gas_consumed += delta;
    }
    fn on_context_unloaded(
        &mut self,
        engine: &mut ExecutionEngine,
        context: &ExecutionContext,
    ) -> VmResult<()> {
        // Internal CALL/CALL_L/CALLA/_initialize clones share their EvaluationStack
        // and ExecutionContextState with their caller. Their RET cannot change the
        // current contract, snapshot, call flags or fee-whitelist state, so avoid
        // repeating the cross-contract refresh on this hot path. Cross-contract
        // calls (including dynamic self-calls, which share `Arc<Script>`) allocate a
        // fresh EvaluationStack and must run the full unload path below.
        let popped_to_native_callback = self
            .native_callback_depths
            .last()
            .copied()
            .is_some_and(|depth| engine.invocation_stack().len() == depth);
        if popped_to_native_callback {
            self.native_callback_depths.pop();
        }
        let is_cross_contract_unload = engine
            .current_context()
            .is_none_or(|current_ctx| !current_ctx.shares_evaluation_stack_with(context));
        if !is_cross_contract_unload {
            if let Some(diagnostic) = self.diagnostic.as_mut() {
                diagnostic.context_unloaded(context);
            }
            self.finish_pending_native_completion(engine)?;
            if popped_to_native_callback
                && let Some(exception) = engine.uncaught_exception().cloned()
            {
                return Err(neo_vm::VmError::UnhandledException(exception));
            }
            return Ok(());
        }

        self.invalidate_fee_whitelist();
        // DEADLOCK FIX: When CALL creates a callee context via clone_with_position,
        // caller and callee share the same `states: Arc<RwLock<HashMap>>`. Looking up
        // the same TypeId (ExecutionContextState) returns the same Arc<Mutex<T>>.
        // Holding the callee's lock while trying to lock the caller's state is a
        // same-thread reentrant lock on a non-reentrant parking_lot::Mutex → deadlock.
        //
        // Fix: extract all needed values from the callee state, drop the lock, THEN
        // acquire the caller state lock.
        let state_arc =
            context.get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
        // Phase 1: Extract values under a short-lived lock. Do not reset the
        // shared state yet: same-script unloads (for example `_initialize`
        // frames cloned from the real contract method) reuse the same
        // ExecutionContextState, and clearing `is_dynamic_call` here would make
        // the later cross-contract unload lose the null sentinel it needs to
        // push for void dynamic calls.
        let (snapshot_cache, owns_snapshot_overlay, notification_count, is_dynamic_call) = {
            let mut state = state_arc.lock();
            let owns_overlay = state.owns_snapshot_overlay;
            let snapshot = if owns_overlay {
                state.owns_snapshot_overlay = false;
                state.snapshot_cache.take()
            } else {
                None
            };
            let notif_count = state.notification_count;
            let dynamic_call = state.is_dynamic_call;
            if is_cross_contract_unload {
                state.notification_count = 0;
                state.is_dynamic_call = false;
            }
            (snapshot, owns_overlay, notif_count, dynamic_call)
        };
        // Phase 2: Commit snapshot and propagate state to caller.
        if is_cross_contract_unload {
            if engine.uncaught_exception().is_none() {
                if owns_snapshot_overlay && let Some(mut snapshot) = snapshot_cache {
                    // Commit errors must not be swallowed: continuing as if
                    // the callee's state changes were persisted would make
                    // the engine's visible state diverge from storage. The
                    // failed call faults the engine like any other host
                    // failure (review §4.2).
                    snapshot.commit_and_drain().map_err(|error| {
                        VmError::invalid_operation_msg(format!(
                            "cross-contract snapshot commit failed: {error}"
                        ))
                    })?;
                    if self.recycled_overlays.len() < 8
                        && let Some(overlay) = Arc::get_mut(&mut snapshot)
                        && overlay.detach_child_for_reuse()
                    {
                        self.recycled_overlays.push(snapshot);
                    }
                }
                if let Some(current_ctx) = engine.current_context() {
                    let current_state_arc = current_ctx
                        .get_state_with_factory::<ExecutionContextState, _>(
                            ExecutionContextState::new,
                        );
                    let mut current_state = current_state_arc.lock();
                    current_state.notification_count = current_state
                        .notification_count
                        .saturating_add(notification_count);
                    if is_dynamic_call {
                        let return_count = context.evaluation_stack().len();
                        match return_count {
                            0 => {
                                engine.push(StackItem::null())?;
                            }
                            1 => {
                                // Single return value is already on the evaluation stack and will be
                                // propagated by the VM according to the configured return count.
                            }
                            _ => {
                                return Err(VmError::invalid_operation_msg(
                                    "Multiple return values are not allowed in cross-contract calls.",
                                ));
                            }
                        }
                    }
                }
            } else {
                if notification_count > 0 {
                    if notification_count >= self.notifications.len() {
                        self.notifications.clear();
                    } else {
                        let retain = self.notifications.len() - notification_count;
                        self.notifications.truncate(retain);
                    }
                }
                self.contracts
                    .retain(|hash, _| self.native_registry.is_native(hash));
                self.contract_query_results.clear();
                self.native_fee_whitelist.clear();
                self.native_blocked_accounts.clear();
                if owns_snapshot_overlay
                    && let Some(mut snapshot) = snapshot_cache
                    && self.recycled_overlays.len() < 8
                    && let Some(overlay) = Arc::get_mut(&mut snapshot)
                    && overlay.detach_child_for_reuse()
                {
                    self.recycled_overlays.push(snapshot);
                }
            }
        }
        self.refresh_context_tracking_with_vm(engine)
            .map_err(|e| VmError::invalid_operation_msg(e.to_string()))?;
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            diagnostic.context_unloaded(context);
        }
        engine.set_call_flags(self.call_flags);
        self.finish_pending_native_completion(engine)?;
        if popped_to_native_callback && let Some(exception) = engine.uncaught_exception().cloned() {
            return Err(neo_vm::VmError::UnhandledException(exception));
        }
        Ok(())
    }

    #[inline]
    fn pre_execute_instruction(
        &mut self,
        engine: &mut ExecutionEngine,
        instruction: &Instruction,
    ) -> VmResult<()> {
        // C# captures the whitelist flag in `_whitelisted` before every
        // instruction, so the charges made later in the same instruction see
        // the state it started with.
        self.capture_whitelisted_for_engine(engine);
        if !self.use_dynamic_pricing {
            let opcode_price = Self::get_opcode_price(instruction.opcode.byte());
            if opcode_price > 0 {
                // C# `AddFee(_execFeeFactor * OpCodePriceTable[op], false)`.
                self.add_cpu_fee(opcode_price)
                    .map_err(map_core_error_to_vm_error)?;
            }
        }
        if let Some(profiler) = self.profiler.as_ref() {
            profiler.record_opcode(instruction.opcode.byte());
        }
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            diagnostic.pre_execute_instruction_with_engine(engine, instruction);
        }
        Ok(())
    }
    #[inline]
    fn needs_post_execute(&self) -> bool {
        self.use_dynamic_pricing || self.diagnostic.is_some()
    }
    #[inline]
    fn post_execute_instruction(
        &mut self,
        engine: &mut ExecutionEngine,
        instruction: Option<&Instruction>,
        run_stats: &neo_vm::run_stats::RunStats,
    ) -> VmResult<()> {
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            // C# `ApplicationEngine.PostExecuteInstruction` reports the
            // implicit RET to the diagnostic when there is no current
            // instruction.
            diagnostic.post_execute_instruction_with_engine(
                engine,
                instruction.unwrap_or(&Instruction::ret()),
            );
        }
        if self.use_dynamic_pricing {
            // C# charges the instruction from the `RunStats` collected while it
            // executed; the implicit RET has no instruction and costs nothing.
            let price = instruction.map_or(0, |instruction| {
                self.opcode_v1(
                    i64::from(self.exec_fee_factor),
                    instruction.opcode.byte(),
                    run_stats,
                )
            });
            self.add_femto_gas(price, true)
                .map_err(map_core_error_to_vm_error)?;
        }
        Ok(())
    }
    /// Handles CALLT opcode - calls a contract method via method token.
    ///
    /// This implements the C# ApplicationEngine.OnCallT logic:
    /// 1. Validates call flags (ReadStates | AllowCall)
    /// 2. Gets the current contract's NEF tokens
    /// 3. Looks up the method token by index
    /// 4. Pops the required arguments from the stack
    /// 5. Performs the cross-contract call
    fn on_callt(&mut self, engine: &mut ExecutionEngine, token_id: u16) -> VmResult<()> {
        // 1. Validate call flags - need ReadStates | AllowCall
        let required_flags = CallFlags::READ_STATES | CallFlags::ALLOW_CALL;
        let current_flags = self.get_current_call_flags().map_err(|e| {
            VmError::invalid_operation_msg(format!("Failed to get call flags: {e}"))
        })?;
        if !current_flags.contains(required_flags) {
            return Err(VmError::invalid_operation_msg(format!(
                "CALLT requires {required_flags:?} but current context has {current_flags:?}"
            )));
        }
        // 2. Get the current execution context and contract state
        let context = engine
            .current_context()
            .ok_or_else(|| VmError::invalid_operation_msg("No current execution context"))?;
        let state_arc =
            context.get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
        let contract = {
            let state = state_arc.lock();
            state.contract.clone().ok_or_else(|| {
                VmError::invalid_operation_msg("No contract in current execution context")
            })?
        };
        // 3. Validate token index and get the method token
        let token_idx = token_id as usize;
        if token_idx >= contract.nef.tokens.len() {
            return Err(VmError::invalid_operation_msg(format!(
                "Token index {token_idx} out of range (max: {})",
                contract.nef.tokens.len()
            )));
        }
        let token = &contract.nef.tokens[token_idx];
        // 4. Validate stack has enough parameters
        let stack_count = context.evaluation_stack().len();
        if (token.parameters_count as usize) > stack_count {
            return Err(VmError::invalid_operation_msg(format!(
                "CALLT token requires {} parameters but stack has {stack_count}",
                token.parameters_count
            )));
        }
        // 5. Pop arguments from the stack (in reverse order)
        let mut args = Vec::with_capacity(token.parameters_count as usize);
        for _ in 0..token.parameters_count {
            args.push(engine.pop()?);
        }
        // 6. Look up the target contract
        let target_contract = match self.fetch_contract(&token.hash) {
            Ok(contract) => contract,
            Err(err @ Error::NotFound { .. }) => {
                // C# v3.11.2 `CallContractInternal(chargeCallFee: true)`: the
                // disk-read fee is charged before the existence error is raised.
                self.add_contract_call_fee(None)
                    .map_err(map_core_error_to_vm_error)?;
                return Err(VmError::invalid_operation_msg(format!(
                    "Failed to fetch contract {}: {err}",
                    token.hash
                )));
            }
            Err(err) => {
                return Err(VmError::invalid_operation_msg(format!(
                    "Failed to fetch contract {}: {err}",
                    token.hash
                )));
            }
        };
        // C# v3.11.2: deployed (non-native) contracts pay the disk-read fee.
        self.add_contract_call_fee(Some(&target_contract))
            .map_err(map_core_error_to_vm_error)?;
        // 7. Find the method descriptor in the target contract's ABI
        let method = target_contract
            .manifest
            .abi
            .get_method_ref(&token.method, token.parameters_count as usize)
            .ok_or_else(|| {
                VmError::invalid_operation_msg(format!(
                    "Method '{}' with {} parameters not found in contract {}",
                    token.method, token.parameters_count, token.hash
                ))
            })?;
        // 8. Execute the cross-contract call
        self.call_contract_internal_with_vm(
            engine,
            &target_contract,
            method,
            token.call_flags,
            token.has_return_value,
            args,
            None,
            false,
        )
        .map_err(|e| VmError::invalid_operation_msg(format!("CALLT failed: {e}")))?;
        Ok(())
    }
}

impl ApplicationEngine {
    /// Completes (pops native args and pushes return value) or discards a deferred
    /// native call once execution unwinds back to its `native_frame_depth`.
    fn finish_pending_native_completion(&mut self, engine: &mut ExecutionEngine) -> VmResult<()> {
        let depth = engine.invocation_stack().len();
        if engine.uncaught_exception().is_some() {
            while self
                .pending_native_completions
                .last()
                .is_some_and(|completion| completion.native_frame_depth >= depth)
            {
                self.pending_native_completions.pop();
            }
            return Ok(());
        }
        if let Some(completion) = self
            .pending_native_completions
            .pop_if(|completion| completion.native_frame_depth == depth)
        {
            for _ in 0..completion.arg_count {
                engine.pop()?;
            }
            if let Some(return_item) = completion.return_item {
                engine.push(return_item)?;
            }
        }
        Ok(())
    }
}
