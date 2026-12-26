use super::contract_metadata_cache::{
    MetadataScope, contract_metadata_cache, contract_metadata_cache_enabled,
    initialized_contract_metadata_cache,
};
use super::contract_script_cache::cached_contract_script;
use super::*;
use neo_primitives::ContractBasicMethod;
use std::sync::Arc;

// NOTE: The two integration tests that originally lived here
// (`call_contract_uses_execution_state_script_hash_for_caller` and
// `pending_native_callbacks_share_native_invoke_calling_context`) construct a
// concrete `GasToken` and canonical network payloads. Keeping them inside the
// engine crate would create an engine -> native-contracts reverse
// dev-dependency, which the layering forbids. They are relocated verbatim to
// `neo-native-contracts` (see that crate's `native::contracts_engine_tests`),
// which legitimately owns both the engine and the concrete natives. No test
// behaviour is dropped; only ownership moves. See the task-96 handoff.
fn trace_block_range() -> Option<(u32, u32)> {
    crate::env_flags::trace_block_range()
}
fn contract_state_cache_enabled() -> bool {
    crate::env_flags::contract_state_cache_enabled()
}
impl ApplicationEngine {
    #[inline]
    pub(crate) fn block_tracing_enabled() -> bool {
        trace_block_range().is_some()
    }
    #[inline]
    pub(crate) fn should_trace_block(block_idx: u32) -> bool {
        trace_block_range().is_some_and(|(start, end)| block_idx >= start && block_idx <= end)
    }
    pub(super) fn fetch_contract(&mut self, hash: &UInt160) -> Result<Arc<ContractState>> {
        if let Some(contract) = self.contracts.get(hash) {
            return Ok(Arc::clone(contract));
        }
        if contract_state_cache_enabled()
            && !self.native_fee_cache_dirty
            && let Some(contract) = self.native_contract_cache.lock().contract_state(hash)
        {
            self.record_rw_contract_presence_read(hash, true);
            self.contracts.insert(*hash, Arc::clone(&contract));
            self.contracts_dirty = true;
            return Ok(contract);
        }
        // The metadata cache retains the fully deserialized record, keyed by the
        // update counter that produced it. Reading the counter is a two-byte
        // peek into the stored record, so a hit skips NEF checksum verification
        // and manifest deserialization entirely. The peek itself is served from
        // the snapshot's own read path, so it costs no additional storage trip
        // when the record was already touched.
        if let Some(contract) = self.cached_contract_metadata(hash) {
            self.contracts.insert(*hash, Arc::clone(&contract));
            self.contracts_dirty = true;
            return Ok(contract);
        }
        let block_idx = self
            .persisting_block()
            .map_or(0, neo_protocol::payloads::Block::index);
        let diag = Self::should_trace_block(block_idx);
        match self
            .native_state_reader
            .contract(self.snapshot_cache.as_ref(), hash)
        {
            Ok(Some(contract)) => {
                if diag {
                    tracing::warn!(target: "neo", block_index = block_idx, %hash, id = contract.id, "TRACE: fetch_contract found in snapshot");
                }
                let contract = Arc::new(contract);
                self.cache_committed_contract(*hash, Arc::clone(&contract));
                return Ok(contract);
            }
            Ok(None) => {
                if diag {
                    tracing::warn!(target: "neo", block_index = block_idx, %hash, "TRACE: fetch_contract NOT found in snapshot (None)");
                }
            }
            Err(e) => {
                if diag {
                    tracing::warn!(target: "neo", block_index = block_idx, %hash, error = %e, "TRACE: fetch_contract snapshot error");
                }
                return Err(Error::invalid_operation(e.to_string()));
            }
        }
        if let Some(native) = self.native_registry.get(hash) {
            let block_height = self.persisting_index();
            if let Some(contract) = native
                .contract_state_with(&|hf, h| self.is_hardfork_enabled_at(hf, h), block_height)
            {
                if diag {
                    tracing::warn!(target: "neo", block_index = block_idx, %hash, id = contract.id, "TRACE: fetch_contract found as native");
                }
                let contract = Arc::new(contract);
                self.cache_committed_contract(*hash, Arc::clone(&contract));
                return Ok(contract);
            }
        }
        if diag {
            tracing::warn!(target: "neo", block_index = block_idx, %hash, "TRACE: fetch_contract FAILED - not found anywhere");
        }
        Err(Error::not_found(format!("Contract not found: {hash:?}")))
    }
    /// Charges the disk-read fee for cross-contract calls under Huyao
    /// (C# v3.11.2 `AddContractCallFee`): a missing contract or a deployed
    /// (non-native) contract may require a storage read.
    pub(crate) fn add_contract_call_fee(&mut self, contract: Option<&ContractState>) -> Result<()> {
        if !self.is_hardfork_enabled(Hardfork::HfHuyao) {
            return Ok(());
        }
        let requires_disk_read = contract.is_none_or(|contract| contract.id >= 0);
        if requires_disk_read {
            let femto = op_code_prices_v1::READ_FROM_DISK_PRICE
                .checked_mul(self.exec_fee_factor)
                .ok_or_else(|| Error::invalid_operation("Contract call fee overflow"))?;
            self.add_femto_gas(femto, true)?;
        }
        Ok(())
    }
    // Only pinned views have a reusable identity. Memory stores rotate
    // their identity on reset without opting into the no-read epoch lookup.
    fn metadata_scope(&self, epoch: Option<(usize, u64)>) -> Option<MetadataScope> {
        if let Some((store_token, _)) = epoch {
            return Some(MetadataScope::Store(store_token));
        }
        self.snapshot_cache
            .memory_contract_metadata_id()
            .map(MetadataScope::Memory)
    }

    /// Returns a deployed contract record from the process-wide metadata cache.
    ///
    /// Within each store, a different `update_counter` addresses a
    /// different key while a destroyed-and-redeployed contract is removed by
    /// explicit invalidation from the mutation hooks. Engines that already
    /// mutated contract or policy state may hold uncommitted records and never
    /// consult or fill the shared cache.
    pub(crate) fn cached_contract_metadata(&self, hash: &UInt160) -> Option<Arc<ContractState>> {
        const CONTRACT_MANAGEMENT_ID: i32 = -1;
        if !contract_metadata_cache_enabled()
            || self.native_fee_cache_dirty
            || !self.snapshot_cache.has_backing_store()
            || self
                .snapshot_cache
                .has_pending_contract_writes(CONTRACT_MANAGEMENT_ID)
        {
            return None;
        }
        let cache = contract_metadata_cache();
        let mvcc_epoch = self.snapshot_cache.contract_metadata_epoch();
        if let Some((store_token, epoch)) = mvcc_epoch
            && let Some(cached) = cache.get_by_epoch(store_token, epoch, hash)
        {
            self.record_rw_contract_presence_read(hash, true);
            return Some(cached);
        }
        let (contract_id, update_counter) = self
            .native_state_reader
            .contract_id_and_update_counter(self.snapshot_cache.as_ref(), hash)
            .ok()
            .flatten()?;
        let scope = self.metadata_scope(mvcc_epoch)?;
        let contract = cache.get_in(scope, contract_id, hash, update_counter)?;
        if let Some((store_token, epoch)) = mvcc_epoch {
            cache.insert_epoch(store_token, epoch, Arc::clone(&contract));
        }
        Some(contract)
    }

    pub(super) fn is_contract_blocked(&mut self, contract_hash: &UInt160) -> Result<bool> {
        self.is_account_blocked_cached(contract_hash)
    }
    pub(super) fn cache_committed_contract(&mut self, hash: UInt160, contract: Arc<ContractState>) {
        const CONTRACT_MANAGEMENT_ID: i32 = -1;
        self.contracts.insert(hash, Arc::clone(&contract));
        self.contracts_dirty = true;
        if self.native_fee_cache_dirty
            || !self.snapshot_cache.has_backing_store()
            || self
                .snapshot_cache
                .has_pending_contract_writes(CONTRACT_MANAGEMENT_ID)
        {
            // The engine or snapshot holds uncommitted contract mutations; only the
            // per-engine map may observe it.
            return;
        }
        if contract_state_cache_enabled() {
            self.native_contract_cache
                .lock()
                .cache_contract_state(hash, Arc::clone(&contract));
        }
        if contract.id >= 0 && contract_metadata_cache_enabled() {
            let mvcc_epoch = self.snapshot_cache.contract_metadata_epoch();
            let Some(scope) = self.metadata_scope(mvcc_epoch) else {
                return;
            };
            let cache = contract_metadata_cache();
            if let Some((store_token, epoch)) = mvcc_epoch {
                cache.insert_epoch(store_token, epoch, Arc::clone(&contract));
            }
            cache.insert_in(scope, contract);
        }
    }

    /// Drops process-wide metadata for `hash` after a deploy, update or destroy.
    ///
    /// The key already separates update counters, so an upgrade can never read
    /// the previous record. Invalidation additionally covers a
    /// destroy-then-redeploy at the same hash, which would otherwise resurrect
    /// the destroyed incarnation's NEF and manifest.
    fn invalidate_contract_metadata_cache(&self, hash: &UInt160) {
        if let Some(cache) = initialized_contract_metadata_cache() {
            cache.invalidate(hash);
        }
    }

    /// Refreshes the engine's per-tx contract cache after ContractManagement
    /// mutates a contract record. Without this, a queued `_deploy` invocation
    /// would re-fetch the OLD cached `ContractState` and execute the previous
    /// NEF/manifest, producing different `_initialize` static fields than C#.
    pub fn put_contract_cache(&mut self, hash: UInt160, contract: ContractState) {
        self.contracts.insert(hash, Arc::new(contract));
        self.contracts_dirty = true;
        self.invalidate_contract_metadata_cache(&hash);
        self.invalidate_contract_query_results();
    }

    /// Removes a destroyed contract from the current transaction before its
    /// hooks can run, and prevents later transactions from using stale metadata.
    pub fn remove_contract_cache(&mut self, hash: &UInt160) {
        self.contracts.remove(hash);
        self.contracts_dirty = true;
        self.invalidate_contract_metadata_cache(hash);
        self.invalidate_contract_query_results();
    }

    /// Returns a cached serialized `getContract` result. The outer `Option`
    /// distinguishes a miss from a cached contract-absent result. Mutating
    /// transactions use only their private overlay so an eventual FAULT cannot
    /// publish uncommitted contract state to a later transaction.
    pub fn cached_contract_query_result(&self, hash: &UInt160) -> Option<Option<Vec<u8>>> {
        if let Some(cached) = self.contract_query_results.get(hash).cloned() {
            self.record_rw_contract_presence_read(hash, cached.is_some());
            return Some(cached);
        }
        let can_use_shared = !self.native_fee_cache_dirty
            && self.snapshot_cache.has_backing_store()
            && !self
                .snapshot_cache
                .has_pending_contract_writes(Self::CONTRACT_MANAGEMENT_ID);
        if !can_use_shared {
            None
        } else {
            let cached = self
                .native_contract_cache
                .lock()
                .contract_query_result(hash);
            if let Some(ref entry) = cached {
                self.record_rw_contract_presence_read(hash, entry.is_some());
            }
            cached
        }
    }

    /// Caches immutable serialized bytes, never VM containers, so sharing a
    /// result cannot introduce object aliasing between execution engines.
    pub fn cache_contract_query_result(&mut self, hash: UInt160, result: Option<Vec<u8>>) {
        let can_use_shared = !self.native_fee_cache_dirty
            && self.snapshot_cache.has_backing_store()
            && !self
                .snapshot_cache
                .has_pending_contract_writes(Self::CONTRACT_MANAGEMENT_ID);
        if !can_use_shared {
            self.contract_query_results.insert(hash, result);
        } else {
            self.native_contract_cache
                .lock()
                .cache_contract_query_result(hash, result);
        }
    }

    /// Invalidates contract-dependent query results after any contract mutation,
    /// including before reentrant `_deploy` hooks can observe the modified state.
    pub fn invalidate_contract_query_results(&mut self) {
        self.contract_query_results.clear();
        self.native_fee_cache_dirty = true;
        self.native_fee_whitelist.clear();
        self.native_blocked_accounts.clear();
        self.stateless_burst.invalidate_policy();
        self.native_contract_cache
            .lock()
            .invalidate_contract_states();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn load_contract_context(
        &mut self,
        contract: Arc<ContractState>,
        method: &ContractMethodDescriptor,
        flags: CallFlags,
        argument_count: usize,
        previous_context: Option<ExecutionContext>,
        previous_hash: Option<UInt160>,
        has_return_value: bool,
        is_dynamic_call: bool,
    ) -> Result<ExecutionContext> {
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let result = self.load_contract_context_with_vm(
            &mut vm,
            contract,
            method,
            flags,
            argument_count,
            previous_context,
            previous_hash,
            has_return_value,
            is_dynamic_call,
        );
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        result
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn load_contract_context_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
        contract: Arc<ContractState>,
        method: &ContractMethodDescriptor,
        flags: CallFlags,
        argument_count: usize,
        previous_context: Option<ExecutionContext>,
        previous_hash: Option<UInt160>,
        has_return_value: bool,
        is_dynamic_call: bool,
    ) -> Result<ExecutionContext> {
        if method.offset < 0 {
            return Err(Error::invalid_operation(
                "Method offset cannot be negative".to_string(),
            ));
        }
        let script_scope = if self.is_hardfork_enabled(Hardfork::HfHuyao) {
            0
        } else {
            engine
                .current_context()
                .map_or(0, ExecutionContext::context_id)
        };
        let cache_key = (contract.hash, script_scope);
        let cache_matches = self
            .parsed_contract_scripts
            .get(&cache_key)
            .and_then(|(owner, _)| owner.upgrade())
            .is_some_and(|owner| Arc::ptr_eq(&owner, &contract));
        if !cache_matches {
            let parsed = Arc::new(cached_contract_script(&contract.nef.script)?);
            self.parsed_contract_scripts
                .insert(cache_key, (Arc::downgrade(&contract), parsed));
        }
        // Share the cached `Arc<Script>` within the same caller snapshot scope,
        // matching C# `ContractState.Script` reference identity before HF_Huyao.
        let script = Arc::clone(
            &self
                .parsed_contract_scripts
                .get(&cache_key)
                .expect("parsed script cache was just populated")
                .1,
        );
        let rvcount = i32::from(has_return_value);
        let offset = method.offset as usize;
        let contract_for_state = Arc::clone(&contract);
        let prev_hash = previous_hash;
        // The context owns only the metadata it can observe during execution.
        // Keeping the ABI descriptor borrowed avoids cloning every parameter
        // name once during lookup and again while loading the context.
        let is_native = contract_for_state.id < 0;
        let return_type = method.return_type;
        let (native_method_index, method_name, parameter_types) = if is_native {
            if let Some(idx) = contract
                .manifest
                .abi
                .methods
                .iter()
                .position(|candidate| std::ptr::eq(candidate, method))
            {
                (Some(idx), None, Vec::new())
            } else {
                (
                    None,
                    Some(method.name.clone()),
                    method
                        .parameters
                        .iter()
                        .map(|param| param.param_type)
                        .collect(),
                )
            }
        } else {
            (None, None, Vec::new())
        };
        let context = self.load_shared_script_with_state_and_vm(
            engine,
            script,
            rvcount,
            offset,
            move |state| {
                state.call_flags = flags;
                state.script_hash = Some(contract_for_state.hash);
                state.contract = Some(contract_for_state);
                state.method_name = method_name;
                state.native_method_index = native_method_index;
                state.argument_count = argument_count;
                state.return_type = Some(return_type);
                state.parameter_types = parameter_types;
                state.native_calling_script_hash = None;
                state.is_dynamic_call = is_dynamic_call;
                state.calling_context = previous_context;
                state.calling_script_hash = prev_hash;
            },
        )?;
        // Native contracts (`id < 0`) never define `_initialize`; skip the ABI scan.
        if !is_native
            && let Some(init) = contract.manifest.abi.get_method_ref(
                ContractBasicMethod::INITIALIZE,
                ContractBasicMethod::INITIALIZE_P_COUNT as usize,
            )
        {
            if init.offset < 0 {
                return Err(Error::invalid_operation(
                    "Initialization method offset cannot be negative".to_string(),
                ));
            }
            let init_context = context.clone_with_position(init.offset as usize);
            engine
                .load_context_with_host(init_context, Some(self))
                .map_err(|e| Error::invalid_operation(e.to_string()))?;
            self.refresh_context_tracking_with_vm(engine)?;
        }
        Ok(context)
    }
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn call_contract_internal(
        &mut self,
        contract: &Arc<ContractState>,
        method: &ContractMethodDescriptor,
        flags: CallFlags,
        has_return_value: bool,
        args: Vec<StackItem>,
        calling_context_override: Option<ExecutionContext>,
        is_dynamic_call: bool,
    ) -> Result<ExecutionContext> {
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let result = self.call_contract_internal_with_vm(
            &mut vm,
            contract,
            method,
            flags,
            has_return_value,
            args,
            calling_context_override,
            is_dynamic_call,
        );
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        result
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn call_contract_internal_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
        contract: &Arc<ContractState>,
        method: &ContractMethodDescriptor,
        mut flags: CallFlags,
        has_return_value: bool,
        args: Vec<StackItem>,
        calling_context_override: Option<ExecutionContext>,
        is_dynamic_call: bool,
    ) -> Result<ExecutionContext> {
        if args.len() != method.parameters.len() {
            return Err(Error::invalid_operation(format!(
                "Method '{}' expects {} arguments but received {}.",
                method.name,
                method.parameters.len(),
                args.len()
            )));
        }
        if has_return_value != (method.return_type != ContractParameterType::Void) {
            return Err(Error::invalid_operation(
                "The return value type does not match.".to_string(),
            ));
        }
        if self.is_contract_blocked(&contract.hash)? {
            return Err(Error::invalid_operation(format!(
                "The contract {} has been blocked.",
                contract.hash
            )));
        }
        let previous_context = match calling_context_override {
            Some(context) => context,
            None => engine
                .current_context()
                .cloned()
                .ok_or_else(|| Error::invalid_operation("No current execution context"))?,
        };
        let state_arc = previous_context
            .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
        let (calling_flags, executing_contract, previous_hash_from_state) = {
            let state = state_arc.lock();
            (state.call_flags, state.contract.clone(), state.script_hash)
        };
        let previous_hash = previous_hash_from_state
            .or_else(|| UInt160::from_bytes(&previous_context.script_hash()).ok())
            .ok_or_else(|| Error::invalid_operation("Invalid script hash in execution context"))?;
        if method.safe {
            flags.remove(CallFlags::WRITE_STATES | CallFlags::ALLOW_NOTIFY);
        } else if let Some(executing_contract) = executing_contract
            && !executing_contract.manifest.can_call(
                &contract.manifest,
                &contract.hash,
                &method.name,
            )
        {
            return Err(Error::invalid_operation(format!(
                "Cannot call method {} of contract {} from contract {previous_hash}.",
                method.name, contract.hash
            )));
        }
        flags &= calling_flags;
        self.increment_invocation_counter(&contract.hash);
        let new_context = self.load_contract_context_with_vm(
            engine,
            Arc::clone(contract),
            method,
            flags,
            args.len(),
            Some(previous_context),
            Some(previous_hash),
            has_return_value,
            is_dynamic_call,
        )?;
        {
            let context_mut = engine
                .current_context_mut()
                .ok_or_else(|| Error::invalid_operation("No current execution context"))?;
            // The native CALLNATIVE handler pops arguments in declaration order
            // (arg[0] first). Therefore arg[0] must be the topmost item here;
            // push in reverse order to match C# CallContractInternal's stack
            // layout and preserve the original argument order for the callee.
            for arg in args.into_iter().rev() {
                context_mut
                    .push(arg)
                    .map_err(|err| Error::invalid_operation(err.to_string()))?;
            }
        }
        // Loading the contract (and its optional initialize frame) already
        // refreshed the cached context state. Charging a fixed fee and pushing
        // arguments do not replace the current context or its snapshot.
        Ok(new_context)
    }
    /// Dynamically invokes a contract method (C# `System.Contract.Call`):
    /// validates the method name and contract state, applies the call flags,
    /// pushes the arguments, and enters the callee's execution context.
    pub fn call_contract_dynamic(
        &mut self,
        contract_hash: &UInt160,
        method: &str,
        call_flags: CallFlags,
        args: Vec<StackItem>,
    ) -> Result<()> {
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let result =
            self.call_contract_dynamic_with_vm(&mut vm, contract_hash, method, call_flags, args);
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        result
    }
    /// Dynamically invokes a contract method using an already-borrowed `ExecutionEngine`.
    pub(crate) fn call_contract_dynamic_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
        contract_hash: &UInt160,
        method: &str,
        call_flags: CallFlags,
        args: Vec<StackItem>,
    ) -> Result<()> {
        let profiler = self.profiler.clone();
        let started = profiler.as_ref().map(|_| std::time::Instant::now());
        let argument_count = profiler.as_ref().map(|_| args.len());
        let result = self.call_contract_dynamic_inner_with_vm(
            engine,
            contract_hash,
            method,
            call_flags,
            args,
        );
        if let (Some(profiler), Some(started), Some(argument_count)) =
            (profiler, started, argument_count)
        {
            profiler.record_contract_call(
                *contract_hash,
                method,
                argument_count,
                started.elapsed(),
            );
        }
        result
    }

    fn call_contract_dynamic_inner_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
        contract_hash: &UInt160,
        method: &str,
        call_flags: CallFlags,
        args: Vec<StackItem>,
    ) -> Result<()> {
        let block_idx = self
            .persisting_block()
            .map_or(0, neo_protocol::payloads::Block::index);
        let diag = Self::should_trace_block(block_idx);
        if method.starts_with('_') {
            return Err(Error::invalid_operation(format!(
                "Method name '{method}' cannot start with underscore."
            )));
        }
        // C# v3.11.2 `CallContract`: the disk-read fee is charged for a missing
        // contract as well, before the existence error is raised.
        let contract = match self.fetch_contract(contract_hash) {
            Ok(contract) => contract,
            Err(err @ Error::NotFound { .. }) => {
                self.add_contract_call_fee(None)?;
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        self.add_contract_call_fee(Some(&contract))?;
        if diag {
            let caller = self
                .get_calling_script_hash()
                .map_or_else(|| "none".to_string(), |h| h.to_string());
            let current = self
                .current_script_hash()
                .map_or_else(|| "none".to_string(), |h| h.to_string());
            tracing::warn!(target: "neo", block_index = block_idx, %contract_hash, method, args_len = args.len(), caller, current, "TRACE: call_contract_dynamic");
        }
        let method_descriptor = contract
            .manifest
            .abi
            .get_method_ref(method, args.len())
            .ok_or_else(|| {
                let available: Vec<String> = contract.manifest.abi.methods.iter()
                    .map(|m| format!("{}({})", m.name, m.parameters.len()))
                    .collect();
                if diag {
                    tracing::warn!(target: "neo", block_index = block_idx, %contract_hash, method, args_len = args.len(), ?available, "TRACE: method NOT FOUND in ABI");
                }
                Error::invalid_operation(format!(
                    "Method \"{method}\" with {} parameter(s) doesn't exist in the contract {contract_hash}.",
                    args.len(),
                ))
            })?;
        if diag {
            tracing::warn!(target: "neo", block_index = block_idx, %contract_hash, method, offset = method_descriptor.offset, "TRACE: method found, calling internal");
        }
        let has_return_value = method_descriptor.return_type != ContractParameterType::Void;
        if has_return_value
            && !diag
            && self.diagnostic.is_none()
            && self.profiler.is_none()
            && matches!(contract.id, -2 | -3)
            && method_descriptor.safe
            && self.try_inline_stateless_native_call_with_vm(engine, &contract, method, &args)?
        {
            return Ok(());
        }
        let _context = self.call_contract_internal_with_vm(
            engine,
            &contract,
            method_descriptor,
            call_flags,
            has_return_value,
            args,
            None,
            true,
        )?;
        Ok(())
    }

    /// Zero-frame fast path for pure stateless native contracts (`StdLib` id -2
    /// and `CryptoLib` id -3) invoked via `System.Contract.Call`.
    ///
    /// Executes the method directly without allocating a native stub
    /// `ExecutionContext`, `Arc<Script>`, or `Mutex<ExecutionContextState>`,
    /// and without acquiring `native_contract_cache`'s mutex, while charging
    /// the exact same femtoGAS (`PUSH0 + SYSCALL CallNative + native fee + RET`),
    /// advancing `instructions_executed` by `+3`, enforcing invocation/stack
    /// limits and blocked-contract checks, and falling back seamlessly to
    /// `call_contract_internal_with_vm` on any error, out-of-gas, or unhandled method.
    fn try_inline_stateless_native_call_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
        contract: &Arc<ContractState>,
        method: &str,
        args: &[StackItem],
    ) -> Result<bool> {
        let limits = *engine.limits();
        if engine.invocation_stack().len() >= limits.max_invocation_stack_size as usize {
            return Ok(false);
        }
        if engine.instructions_executed.saturating_add(3) > limits.max_instructions {
            return Ok(false);
        }
        let max_stack = limits.max_stack_size as usize;
        if args.len() > 3
            && engine
                .reference_counter()
                .count()
                .saturating_add(args.len() + 2)
                > max_stack
        {
            return Ok(false);
        }
        if self.is_contract_blocked(&contract.hash)? {
            return Ok(false);
        }
        let Some(native) = self.native_registry.get(&contract.hash) else {
            return Ok(false);
        };
        let block_height = self.persisting_index();
        if !native.is_active_with(&|hf, h| self.is_hardfork_enabled_at(hf, h), block_height) {
            return Ok(false);
        }
        // Locate the active static NativeMethod directly without locking `native_contract_cache`.
        let mut matched: Option<&NativeMethod> = None;
        for m in native.methods() {
            if m.name == method
                && m.parameters.len() == args.len()
                && m.active_in
                    .is_none_or(|hf| self.is_hardfork_enabled_at(hf, block_height))
                && m.deprecated_in
                    .is_none_or(|hf| !self.is_hardfork_enabled_at(hf, block_height))
            {
                matched = Some(m);
                break;
            }
        }
        let Some(method_meta) = matched else {
            return Ok(false);
        };
        if method_meta.required_call_flags != 0
            || method_meta.committee_only
            || method_meta.cpu_fee < 0
            || method_meta.storage_fee < 0
        {
            return Ok(false);
        }

        let huyao_enabled = self.is_hardfork_enabled(Hardfork::HfHuyao);
        let factor = i128::from(self.exec_fee_factor);
        let stub_femto: i128 = if self.use_dynamic_pricing {
            let static_coeffs = &op_code_prices_v1::STATIC_COEFFICIENTS;
            let coeff = i128::from(static_coeffs[OpCode::PUSH0.byte() as usize])
                + i128::from(static_coeffs[OpCode::SYSCALL.byte() as usize])
                + if huyao_enabled {
                    i128::from(op_code_prices_v1::CALL_NATIVE_PRICE)
                } else {
                    0
                }
                + i128::from(static_coeffs[OpCode::RET.byte() as usize]);
            match coeff.checked_mul(factor) {
                Some(v) => v,
                None => return Ok(false),
            }
        } else {
            let units = i128::from(Self::OPCODE_PRICE_TABLE[OpCode::PUSH0.byte() as usize])
                + i128::from(Self::OPCODE_PRICE_TABLE[OpCode::SYSCALL.byte() as usize])
                + i128::from(Self::OPCODE_PRICE_TABLE[OpCode::RET.byte() as usize]);
            let Some(base) = units
                .checked_mul(factor)
                .and_then(|v| v.checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER)))
            else {
                return Ok(false);
            };
            if huyao_enabled {
                let Some(cn) = i128::from(op_code_prices_v1::CALL_NATIVE_PRICE).checked_mul(factor)
                else {
                    return Ok(false);
                };
                match base.checked_add(cn) {
                    Some(v) => v,
                    None => return Ok(false),
                }
            } else {
                base
            }
        };

        let native_femto: i128 = if method_meta.cpu_fee != 0 || method_meta.storage_fee != 0 {
            let cpu_pico = i128::from(method_meta.cpu_fee).checked_mul(factor);
            let storage_pico = i128::from(method_meta.storage_fee)
                .checked_mul(i128::from(self.storage_price))
                .and_then(|v| v.checked_mul(i128::from(FEE_FACTOR)));
            let Some(total_pico) =
                cpu_pico.and_then(|c| storage_pico.and_then(|s| c.checked_add(s)))
            else {
                return Ok(false);
            };
            match total_pico.checked_mul(i128::from(OPCODE_PRICE_MULTIPLIER)) {
                Some(v) => v,
                None => return Ok(false),
            }
        } else {
            0
        };

        let Some(total_femto) = stub_femto.checked_add(native_femto) else {
            return Ok(false);
        };
        let saved_fee = self.fee_consumed;
        let saved_gas = self.gas_consumed;
        if self.add_femto_gas_i128(total_femto, true).is_err() {
            self.fee_consumed = saved_fee;
            self.gas_consumed = saved_gas;
            return Ok(false);
        }

        let Some(Ok(return_item)) =
            native.try_invoke_stack_items_with_vm(self, engine, method, args, huyao_enabled)
        else {
            self.fee_consumed = saved_fee;
            self.gas_consumed = saved_gas;
            return Ok(false);
        };
        if !self.pending_native_calls.is_empty() {
            self.fee_consumed = saved_fee;
            self.gas_consumed = saved_gas;
            return Ok(false);
        }

        // Push the return item onto the caller's evaluation stack. If pushing
        // exceeds `max_stack_size` (e.g. deserializing a huge compound), undo
        // and fall back to canonical execution so the exact VM fault fires.
        if engine.push(return_item).is_err() {
            self.fee_consumed = saved_fee;
            self.gas_consumed = saved_gas;
            return Ok(false);
        }
        if engine.reference_counter().count() > max_stack {
            let _ = engine.pop();
            self.fee_consumed = saved_fee;
            self.gas_consumed = saved_gas;
            return Ok(false);
        }

        self.increment_invocation_counter(&contract.hash);
        engine.instructions_executed += 3;
        Ok(true)
    }

    /// Invokes native `NEP-17::transfer` without a pre-loaded entry `ExecutionContext`.
    ///
    /// Preserves contract resolution, call fees, blocklist checks, invocation
    /// counters, ABI lookup, dynamic call flags, and `is_dynamic_call`. The
    /// native frame's snapshot overlay is returned with `owns_snapshot_overlay`
    /// cleared so the caller commits it only after the trailing `ASSERT` succeeds.
    pub(super) fn call_direct_native_transfer_deferred(
        &mut self,
        contract_hash: &UInt160,
        args: Vec<StackItem>,
        entry_hash: UInt160,
    ) -> Result<Option<Arc<PersistenceDataCache>>> {
        let profiler = self.profiler.clone();
        let started = profiler.as_ref().map(|_| std::time::Instant::now());
        let argument_count = profiler.as_ref().map(|_| args.len());
        let result =
            self.call_direct_native_transfer_deferred_inner(contract_hash, args, entry_hash);
        if let (Some(profiler), Some(started), Some(argument_count)) =
            (profiler, started, argument_count)
        {
            profiler.record_contract_call(
                *contract_hash,
                "transfer",
                argument_count,
                started.elapsed(),
            );
        }
        result
    }

    fn call_direct_native_transfer_deferred_inner(
        &mut self,
        contract_hash: &UInt160,
        args: Vec<StackItem>,
        entry_hash: UInt160,
    ) -> Result<Option<Arc<PersistenceDataCache>>> {
        if self.entry_script_hash.is_none() {
            self.entry_script_hash = Some(entry_hash);
        }
        let contract = match self.fetch_contract(contract_hash) {
            Ok(contract) => contract,
            Err(err @ Error::NotFound { .. }) => {
                self.add_contract_call_fee(None)?;
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        self.add_contract_call_fee(Some(&contract))?;
        let method_descriptor = contract
            .manifest
            .abi
            .get_method_ref("transfer", args.len())
            .ok_or_else(|| {
                Error::invalid_operation(format!(
                    "Method \"transfer\" with {} parameter(s) doesn't exist in the contract {contract_hash}.",
                    args.len(),
                ))
            })?;
        let has_return_value = method_descriptor.return_type != ContractParameterType::Void;
        if self.is_contract_blocked(&contract.hash)? {
            return Err(Error::invalid_operation(format!(
                "The contract {} has been blocked.",
                contract.hash
            )));
        }
        self.increment_invocation_counter(&contract.hash);
        let new_context = self.load_contract_context(
            Arc::clone(&contract),
            method_descriptor,
            CallFlags::ALL,
            args.len(),
            None,
            Some(entry_hash),
            has_return_value,
            true,
        )?;
        let native_overlay = {
            let state_arc = new_context
                .get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let mut state = state_arc.lock();
            if state.owns_snapshot_overlay {
                state.owns_snapshot_overlay = false;
                state.snapshot_cache.clone()
            } else {
                None
            }
        };
        let mut vm = self.vm_engine.take();
        let res: Result<()> = (|| {
            let context_mut = vm
                .current_context_mut()
                .ok_or_else(|| Error::invalid_operation("No current execution context"))?;
            for arg in args.into_iter().rev() {
                context_mut
                    .push(arg)
                    .map_err(|err| Error::invalid_operation(err.to_string()))?;
            }
            Ok(())
        })();
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        res?;
        Ok(native_overlay)
    }
    /// Calls a contract from a native contract context with the calling hash set
    /// to the native contract.
    ///
    /// This mirrors C# `ApplicationEngine.CallFromNativeContractAsync` by:
    /// - Using `CallFlags::ALL`
    /// - Bypassing the underscore method-name restriction
    /// - Setting `native_calling_script_hash` on the new context
    ///
    /// The call is loaded immediately; execution continues when the VM resumes.
    pub fn call_from_native_contract_dynamic(
        &mut self,
        calling_script_hash: &UInt160,
        contract_hash: &UInt160,
        method: &str,
        has_return_value: bool,
        args: Vec<StackItem>,
    ) -> Result<()> {
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let result = self.call_from_native_contract_dynamic_with_context_and_vm(
            &mut vm,
            calling_script_hash,
            contract_hash,
            method,
            has_return_value,
            args,
            None,
        );
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        result
    }

    /// Variant of [`Self::call_from_native_contract_dynamic`] using an already-borrowed
    /// `ExecutionEngine` (safe inside scoped `execute_with_host` syscalls).
    pub(crate) fn call_from_native_contract_dynamic_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
        calling_script_hash: &UInt160,
        contract_hash: &UInt160,
        method: &str,
        has_return_value: bool,
        args: Vec<StackItem>,
    ) -> Result<()> {
        self.call_from_native_contract_dynamic_with_context_and_vm(
            engine,
            calling_script_hash,
            contract_hash,
            method,
            has_return_value,
            args,
            None,
        )
    }

    fn call_from_native_contract_dynamic_with_context_and_vm(
        &mut self,
        engine: &mut ExecutionEngine,
        calling_script_hash: &UInt160,
        contract_hash: &UInt160,
        method: &str,
        has_return_value: bool,
        args: Vec<StackItem>,
        calling_context_override: Option<ExecutionContext>,
    ) -> Result<()> {
        let contract = self.fetch_contract(contract_hash)?;
        let method_descriptor = contract
            .manifest
            .abi
            .get_method_ref(method, args.len())
            .ok_or_else(|| {
                Error::invalid_operation(format!(
                    "Method \"{method}\" with {} parameter(s) doesn't exist in the contract {contract_hash}.",
                    args.len(),
                ))
            })?;
        if let Some(diagnostic) = self.diagnostic.as_mut() {
            diagnostic.call_from_native(contract_hash, method, &args);
        }
        let target_depth = engine.invocation_stack().len();
        let context = self.call_contract_internal_with_vm(
            engine,
            &contract,
            method_descriptor,
            CallFlags::ALL,
            has_return_value,
            args,
            calling_context_override,
            false,
        )?;
        self.native_callback_depths.push(target_depth);
        let state_arc =
            context.get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
        state_arc.lock().native_calling_script_hash = Some(*calling_script_hash);
        // Refresh cached hashes so `GetCallingScriptHash` sees the native caller.
        self.refresh_context_tracking_with_vm(engine)?;
        Ok(())
    }
    /// Queues a contract call requested by a native contract.
    ///
    /// The queued call will be loaded after the current native syscall finishes,
    /// ensuring the native return value is pushed to the correct context.
    ///
    /// Public because concrete native contracts (NEP-17 `onNEP17Payment`
    /// callbacks) live in the `neo-native-contracts` crate and must be able to
    /// queue callbacks across the crate boundary.
    pub fn queue_contract_call_from_native(
        &mut self,
        calling_script_hash: UInt160,
        contract_hash: UInt160,
        method: impl Into<String>,
        has_return_value: bool,
        args: Vec<StackItem>,
    ) {
        self.pending_native_calls.push(PendingNativeCall {
            calling_script_hash,
            contract_hash,
            method: method.into(),
            has_return_value,
            args,
        });
    }

    /// Loads any queued native calls (FIFO order) into the VM.
    ///
    /// This is invoked by `System.Contract.CallNative` after a native method
    /// returns, and may also be called directly by tests.
    ///
    /// Every callback uses the native-invoke context for caller hashes, call flags,
    /// witness checks, and manifest permission checks. Using the previously loaded
    /// callback for any of these makes a later native-originated call look like a
    /// contract-to-contract call (MainNet block 3464675).
    pub fn process_pending_native_calls(&mut self) -> Result<()> {
        if self.pending_native_calls.is_empty() {
            return Ok(());
        }
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let result = self.process_pending_native_calls_with_vm(&mut vm);
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        result
    }

    /// Variant of [`Self::process_pending_native_calls`] using an already-borrowed
    /// `ExecutionEngine` (safe inside scoped `execute_with_host` syscalls).
    pub(crate) fn process_pending_native_calls_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<()> {
        if self.pending_native_calls.is_empty() {
            return Ok(());
        }
        let native_invoke_context = engine
            .current_context()
            .cloned()
            .ok_or_else(|| Error::invalid_operation("No current execution context".to_string()))?;
        let pending = std::mem::take(&mut self.pending_native_calls);
        for call in pending.into_iter().rev() {
            self.call_from_native_contract_dynamic_with_context_and_vm(
                engine,
                &call.calling_script_hash,
                &call.contract_hash,
                &call.method,
                call.has_return_value,
                call.args,
                Some(native_invoke_context.clone()),
            )?;
        }
        Ok(())
    }
}
