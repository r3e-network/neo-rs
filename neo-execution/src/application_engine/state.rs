use super::*;
use crate::error::CoreResult;

mod constructors;
mod registration;

pub(crate) use registration::InteropRegistration;

#[cfg(test)]
mod default_interop_tests;

/// Hardforks that are only ever activated on chain through Policy storage.
fn policy_only_hardforks() -> &'static [Hardfork] {
    static FORKS: OnceLock<Vec<Hardfork>> = OnceLock::new();
    FORKS.get_or_init(|| {
        Hardfork::ALL
            .into_iter()
            .filter(|hardfork| !hardfork.is_config_managed())
            .collect()
    })
}

impl ApplicationEngine {
    /// ContractManagement native contract id (`-1`) used to invalidate cached
    /// default-key verification when its storage is written.
    pub(super) const CONTRACT_MANAGEMENT_ID: i32 = -1;

    /// Returns the current VM execution state.
    pub fn state(&self) -> VMState {
        self.vm_engine.engine().state()
    }
    /// Returns the fault exception message as a string slice, if any.
    pub fn fault_exception_string(&self) -> Option<&str> {
        self.fault_exception.as_deref()
    }
    /// Sets the fault exception message.
    pub fn set_fault_exception<S: Into<String>>(&mut self, message: S) {
        self.fault_exception = Some(message.into());
    }
    /// Clears the fault exception message.
    pub fn clear_fault_exception(&mut self) {
        self.fault_exception = None;
    }
    /// Records the unknown-hardfork fault raised by the native dispatch path
    /// (`Policy.activateHardfork` with an unrecognized name; C# v3.11.2
    /// `UnknownHardforkException`). Only the engine-hosted native dispatch
    /// calls this — never contract `THROW` text — mirroring the C#
    /// type-based `UnknownHardforkException.IsInstance` check that
    /// `Blockchain.Persist` rethrows to halt an outdated node.
    pub fn mark_unknown_hardfork_fault(&mut self, hardfork_name: &str) {
        self.unknown_hardfork_fault = Some(hardfork_name.to_string());
    }
    /// Returns the unknown-hardfork name recorded by the native dispatch path,
    /// if any. The ledger turns it into a fatal persistence error (the C#
    /// `Blockchain.Persist` rethrow).
    #[must_use]
    pub fn fault_unknown_hardfork_name(&self) -> Option<&str> {
        self.unknown_hardfork_fault.as_deref()
    }
    /// Stores a typed state value in the engine's state map.
    pub fn set_state<T: Any + Send + Sync>(&mut self, value: T) {
        let mut slot = Some(value);
        let tid = TypeId::of::<T>();
        if tid == TypeId::of::<NativeArgNullMask>() {
            if let Some(v) = (&mut slot as &mut dyn Any).downcast_mut::<Option<NativeArgNullMask>>()
            {
                self.native_arg_null_mask = v.take();
                return;
            }
        } else if tid == TypeId::of::<NativeAnyArgs>() {
            if let Some(v) = (&mut slot as &mut dyn Any).downcast_mut::<Option<NativeAnyArgs>>() {
                self.native_any_args = v.take();
                return;
            }
        } else if tid == TypeId::of::<NativeStackItemOverride>()
            && let Some(v) =
                (&mut slot as &mut dyn Any).downcast_mut::<Option<NativeStackItemOverride>>()
        {
            self.native_stack_item_override = v.take();
            return;
        }
        if let Some(value) = slot {
            self.states.insert(tid, Box::new(value));
        }
    }
    /// Retrieves a reference to a typed state value.
    pub fn get_state<T: Any + Send + Sync>(&self) -> Option<&T> {
        let tid = TypeId::of::<T>();
        if tid == TypeId::of::<NativeArgNullMask>() {
            return self
                .native_arg_null_mask
                .as_ref()
                .and_then(|v| (v as &dyn Any).downcast_ref::<T>());
        }
        if tid == TypeId::of::<NativeAnyArgs>() {
            return self
                .native_any_args
                .as_ref()
                .and_then(|v| (v as &dyn Any).downcast_ref::<T>());
        }
        if tid == TypeId::of::<NativeStackItemOverride>() {
            return self
                .native_stack_item_override
                .as_ref()
                .and_then(|v| (v as &dyn Any).downcast_ref::<T>());
        }
        self.states
            .get(&tid)
            .and_then(|boxed| boxed.downcast_ref::<T>())
    }
    /// Retrieves a mutable reference to a typed state value.
    pub fn get_state_mut<T: Any + Send + Sync>(&mut self) -> Option<&mut T> {
        let tid = TypeId::of::<T>();
        if tid == TypeId::of::<NativeArgNullMask>() {
            return self
                .native_arg_null_mask
                .as_mut()
                .and_then(|v| (v as &mut dyn Any).downcast_mut::<T>());
        }
        if tid == TypeId::of::<NativeAnyArgs>() {
            return self
                .native_any_args
                .as_mut()
                .and_then(|v| (v as &mut dyn Any).downcast_mut::<T>());
        }
        if tid == TypeId::of::<NativeStackItemOverride>() {
            return self
                .native_stack_item_override
                .as_mut()
                .and_then(|v| (v as &mut dyn Any).downcast_mut::<T>());
        }
        self.states
            .get_mut(&tid)
            .and_then(|boxed| boxed.downcast_mut::<T>())
    }
    /// Removes and returns a typed state value.
    pub fn take_state<T: Any + Send + Sync>(&mut self) -> Option<T> {
        let tid = TypeId::of::<T>();
        if tid == TypeId::of::<NativeArgNullMask>() {
            let mut slot = self.native_arg_null_mask.take();
            return (&mut slot as &mut dyn Any)
                .downcast_mut::<Option<T>>()
                .and_then(Option::take);
        }
        if tid == TypeId::of::<NativeAnyArgs>() {
            let mut slot = self.native_any_args.take();
            return (&mut slot as &mut dyn Any)
                .downcast_mut::<Option<T>>()
                .and_then(Option::take);
        }
        if tid == TypeId::of::<NativeStackItemOverride>() {
            let mut slot = self.native_stack_item_override.take();
            return (&mut slot as &mut dyn Any)
                .downcast_mut::<Option<T>>()
                .and_then(Option::take);
        }
        self.states
            .remove(&tid)
            .and_then(|boxed| boxed.downcast::<T>().ok())
            .map(|boxed| *boxed)
    }
    /// Returns the raw `StackItem` forwarded by `System.Contract.CallNative`
    /// for the `ContractParameterType::Any` argument at `index`, if present.
    #[inline]
    pub fn native_any_arg(&self, index: usize) -> Option<&StackItem> {
        static NULL_STACK_ITEM: StackItem = StackItem::Null;
        if index < 32 && (self.native_any_null_mask & (1u32 << index)) != 0 {
            return Some(&NULL_STACK_ITEM);
        }
        self.native_any_args
            .as_ref()
            .and_then(|args| args.0.get(index))
            .and_then(Option::as_ref)
    }
    /// Native OnPersist and PostPersist do not enter the VM loop. The engine
    /// is constructed in `BREAK`, while C# `ApplicationEngine.Execute` records
    /// a successful native persist as `HALT`. Leave `FAULT` and an already
    /// halted engine unchanged.
    pub fn record_native_persist_success(&mut self) {
        if self.state() == VMState::BREAK {
            self.vm_engine.engine_mut().set_state(VMState::HALT);
        }
    }
    /// Transitions an empty-block `OnPersist` engine in-place into a clean
    /// `PostPersist` engine, avoiding a second VM/interop allocation when a block
    /// executes zero application transactions.
    pub fn reset_for_post_persist(&mut self) {
        self.trigger = TriggerType::PostPersist;
        self.gas_consumed = 0;
        self.fee_consumed = 0;
        self.notifications.clear();
        self.logs.clear();
        self.fault_exception = None;
        self.unknown_hardfork_fault = None;
        self.native_arg_null_mask = None;
        self.native_any_args = None;
        self.native_any_null_mask = 0;
        self.native_stack_item_override = None;
        self.storage_iterators.clear();
        self.iterator_tokens.clear();
        self.next_iterator_id = 1;
        self.invocation_counter.clear();
        self.pending_native_calls.clear();
        self.pending_native_completions.clear();
        self.native_callback_depths.clear();
        self.random_times = 0;
        self.nonce_data = Self::initialize_nonce_data(
            self.script_container.as_ref(),
            self.persisting_block.as_deref(),
        );
        self.vm_engine.engine_mut().set_state(VMState::BREAK);
    }

    /// Releases persisting block and container handles when returning an engine to a pool
    /// so post-commit runtime caches own the sole remaining block reference cleanly.
    pub fn detach_persisting_block(&mut self) {
        self.persisting_block = None;
        self.script_container = None;
        self.event_observer = None;
        self.profiler = None;
    }

    /// Drops the engine's references to the block's store snapshot when it is
    /// returned to a pool, so pooled engines do not keep an MVCC snapshot pin
    /// alive between blocks. Every pooled-engine reset installs a fresh
    /// snapshot before the engine executes again.
    pub fn release_snapshot_caches_for_pool(&mut self) {
        static POOLED_EMPTY_SNAPSHOT: OnceLock<Arc<PersistenceDataCache>> = OnceLock::new();
        let placeholder = Arc::clone(
            POOLED_EMPTY_SNAPSHOT.get_or_init(|| Arc::new(PersistenceDataCache::new(true))),
        );
        self.snapshot_cache = Arc::clone(&placeholder);
        self.original_snapshot_cache = placeholder;
    }

    /// Returns true if this engine carries no per-block VM or diagnostic residue
    /// and can be reset for another block's `OnPersist`.
    pub fn can_reuse_for_next_block(&self) -> bool {
        self.diagnostic.is_none()
            && self.unknown_hardfork_fault.is_none()
            && self.fault_exception.is_none()
            && self.vm_engine.engine().invocation_stack().is_empty()
    }

    /// Resets a native persist engine in-place for the next contiguous block's
    /// `OnPersist`, avoiding `ExecutionEngine`, interop-map, and scratch-map
    /// reallocation. Returns `false` when a hardfork transition changes the
    /// VM jump table or registered interop surface so the caller opens a fresh
    /// engine on that boundary block.
    pub fn try_reset_for_next_on_persist(
        &mut self,
        snapshot_cache: Arc<PersistenceDataCache>,
        persisting_block: Arc<Block>,
    ) -> bool {
        if !self.can_reuse_for_next_block() {
            return false;
        }
        let (prev_faun, prev_huyao, prev_cfg_huyao) = self.configured_hardfork_surface;

        self.snapshot_cache = Arc::clone(&snapshot_cache);
        self.original_snapshot_cache = snapshot_cache;
        self.persisting_block = Some(persisting_block);
        self.policy_hardfork_heights = OnceLock::new();
        self.cached_hardfork_mask = OnceLock::new();

        let new_faun = self.is_hardfork_enabled(Hardfork::HfFaun);
        let new_huyao = self.is_hardfork_enabled(Hardfork::HfHuyao);
        let new_cfg_huyao = self
            .protocol_settings
            .is_hardfork_enabled(Hardfork::HfHuyao, self.persisting_index());
        if new_faun != prev_faun || new_huyao != prev_huyao || new_cfg_huyao != prev_cfg_huyao {
            return false;
        }
        self.configured_hardfork_surface = (new_faun, new_huyao, new_cfg_huyao);

        self.trigger = TriggerType::OnPersist;
        self.script_container = None;
        self.gas_limit = TEST_MODE_GAS;
        self.fee_amount = i128::from(TEST_MODE_GAS)
            * i128::from(FEE_FACTOR)
            * i128::from(OPCODE_PRICE_MULTIPLIER);
        self.gas_consumed = 0;
        self.fee_consumed = 0;
        self.fast_gas_cache = None;
        self.fee_whitelist_context = 0;
        self.fee_whitelist_flag = false;
        self.whitelisted = false;
        self.call_flags = CallFlags::ALL;
        self.notifications.clear();
        self.logs.clear();
        self.chain_queries = None;
        self.contracts.clear();
        self.contracts_dirty = true;
        self.suppress_unobserved_notifications = false;
        self.contract_query_results.clear();
        self.native_fee_whitelist.clear();
        self.native_blocked_accounts.clear();
        self.native_fee_cache_dirty = false;
        self.parsed_contract_scripts.clear();
        self.storage_iterators.clear();
        self.iterator_tokens.clear();
        self.next_iterator_id = 1;
        self.current_script_hash = None;
        self.calling_script_hash = None;
        self.current_called_by_entry = true;
        self.native_calling_override = None;
        self.entry_script_hash = None;
        self.invocation_counter.clear();
        self.pending_native_calls.clear();
        self.pending_native_completions.clear();
        self.native_callback_depths.clear();
        self.nonce_data = Self::initialize_nonce_data(None, self.persisting_block.as_deref());
        self.random_times = 0;
        self.fault_exception = None;
        self.unknown_hardfork_fault = None;
        self.native_arg_null_mask = None;
        self.native_any_args = None;
        self.native_any_null_mask = 0;
        self.native_stack_item_override = None;
        self.states.clear();
        self.event_observer = None;
        self.profiler = None;
        if self.rw_set_tracking.swap(false, Ordering::Relaxed)
            && let Some(slot) = &self.rw_set_tracker
        {
            *slot.lock() = None;
        }
        self.vm_engine.engine_mut().reset_for_reuse();

        self.select_hardfork_vm_semantics();
        self.register_native_contracts();
        self.refresh_policy_settings();
        self.fee_consumed = 0;
        self.gas_consumed = 0;
        true
    }
    /// Records the VM state for a transaction in the ledger state tracker.
    pub fn record_transaction_vm_state(&mut self, hash: &UInt256, vm_state: VMState) -> bool {
        if let Some(states) = self.get_state_mut::<LedgerTransactionStates>() {
            states.mark_vm_state(hash, vm_state)
        } else {
            false
        }
    }
    /// Records the VM state for a transaction and notes that it was already persisted
    /// into the outer block snapshot (avoiding redundant `post_persist` rewrites).
    pub fn record_transaction_vm_state_persisted(
        &mut self,
        hash: &UInt256,
        vm_state: VMState,
    ) -> bool {
        if let Some(states) = self.get_state_mut::<LedgerTransactionStates>() {
            states.mark_vm_state_persisted(hash, vm_state)
        } else {
            false
        }
    }
    /// Controls whether terminal native paths may omit unused `NotifyEventArgs`
    /// allocations when receipts, observers, diagnostics, and verification are inactive.
    #[inline]
    pub fn set_suppress_unobserved_notifications(&mut self, suppress: bool) {
        self.suppress_unobserved_notifications = suppress;
    }
    /// Returns `true` when terminal native hooks that cannot be followed by
    /// `System.Runtime.GetNotifications` may skip allocating unused notification payloads.
    #[inline]
    pub fn can_skip_unobserved_terminal_notification(&self) -> bool {
        self.suppress_unobserved_notifications
            && self.diagnostic.is_none()
            && self.event_observer.is_none()
    }
    /// Pushes a stack item onto the evaluation stack.
    pub fn push(&mut self, item: StackItem) -> StdResult<()> {
        self.vm_engine
            .engine_mut()
            .push(item)
            .map_err(|err| err.to_string())
    }
    /// Pops a stack item from the evaluation stack.
    pub fn pop(&mut self) -> StdResult<StackItem> {
        self.vm_engine
            .engine_mut()
            .pop()
            .map_err(|err| err.to_string())
    }
    /// Peeks at a stack item at the given index without removing it.
    pub fn peek(&self, index: usize) -> StdResult<StackItem> {
        self.vm_engine
            .engine()
            .peek(index)
            .map_err(|err| err.to_string())
    }
    /// Returns the invocation stack of execution contexts.
    pub fn invocation_stack(&self) -> &[ExecutionContext] {
        self.vm_engine.engine().invocation_stack()
    }
    /// Returns the script hash of the calling contract.
    pub fn get_calling_script_hash(&self) -> Option<UInt160> {
        self.calling_script_hash
    }
    /// Returns the script hash of the currently executing contract.
    pub fn current_script_hash(&self) -> Option<UInt160> {
        self.current_script_hash
    }
    /// Returns the script hash of the entry point contract.
    pub fn entry_script_hash(&self) -> Option<UInt160> {
        self.entry_script_hash
    }
    /// Synchronizes cached read-only VM metadata whenever a scoped `ExecutionEngine`
    /// enters or exits host-attached execution.
    #[inline]
    pub(super) fn sync_cached_vm_state(&mut self, vm: &ExecutionEngine) {
        self.cached_limits = *vm.limits();
        self.cached_invocation_depth = vm.invocation_stack().len();
        if let Some(ctx) = vm.current_context() {
            self.has_current_context = true;
            self.active_context_state = Some(
                ctx.get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new),
            );
        } else {
            self.has_current_context = false;
            self.active_context_state = None;
        }
    }
    /// Returns the cached invocation-stack depth (safe while `vm_engine` is borrowed).
    #[inline]
    pub fn invocation_stack_depth(&self) -> usize {
        self.cached_invocation_depth
    }
    /// Returns the cached `Arc`-backed reference counter handle (safe while `vm_engine` is borrowed).
    #[inline]
    pub fn reference_counter_handle(&self) -> neo_vm::ReferenceCounter {
        self.cached_ref_counter.clone()
    }
    /// Checks if the current execution context has the required call flags.
    #[inline]
    pub fn has_call_flags(&self, required: CallFlags) -> bool {
        self.has_current_context && self.call_flags.contains(required)
    }
    /// Returns the call flags of the current execution context.
    #[inline]
    pub fn get_current_call_flags(&self) -> VmResult<CallFlags> {
        if self.has_current_context {
            Ok(self.call_flags)
        } else {
            Err(VmError::invalid_operation_simple(
                "No current execution context",
            ))
        }
    }
    /// Returns the execution state of the current context.
    pub fn current_execution_state(&self) -> VmResult<Arc<Mutex<ExecutionContextState>>> {
        self.active_context_state
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| VmError::invalid_operation_msg("No current execution context"))
    }
    /// Returns the index of the block currently being persisted.
    pub fn current_block_index(&self) -> u32 {
        if let Some(block) = self.persisting_block.as_ref() {
            return block.header.index();
        }
        self.native_state_reader
            .current_index(self.snapshot_cache.as_ref())
            .unwrap_or(0)
    }
    /// Selects hardfork-dependent VM semantics from the protocol settings and
    /// the block height this engine executes at. Without this, the engine used
    /// a single shift semantic regardless of the active hardfork (report R06).
    fn select_hardfork_vm_semantics(&mut self) {
        let persisting_idx = self.persisting_index();
        let hf_mask = self.compute_hardfork_mask(persisting_idx);
        self.select_hardfork_vm_semantics_with(persisting_idx, hf_mask);
    }

    pub(super) fn select_hardfork_vm_semantics_with(&mut self, persisting_idx: u32, hf_mask: u32) {
        let mut limits = neo_vm::ExecutionEngineLimits::DEFAULT;
        let gorgon_enabled = (hf_mask & (1u32 << Hardfork::HfGorgon.index())) != 0;
        limits.zero_shift_converts_to_integer = gorgon_enabled;
        limits.pre_gorgon_collection_semantics = !gorgon_enabled;
        self.vm_engine.engine_mut().set_limits(limits);
        self.cached_limits = limits;
        // JumpTable is already selected in ApplicationEngine::with_state.
        // Mirrors C# constructor: pre-Huyao charges statically before each opcode,
        // Huyao+ charges dynamically from RunStats after execution.
        self.use_dynamic_pricing = self
            .protocol_settings
            .is_hardfork_enabled(Hardfork::HfHuyao, persisting_idx);
    }
    /// Returns the timestamp of the block currently being persisted.
    pub fn current_block_timestamp(&self) -> Result<u64, String> {
        self.persisting_block
            .as_deref()
            .map(|block| block.header.timestamp())
            .ok_or_else(|| "GetTime can only be called with Application trigger.".to_string())
    }
    /// Returns the block currently being persisted, if any.
    pub fn persisting_block(&self) -> Option<&Block> {
        self.persisting_block.as_deref()
    }
    /// Returns a cheap `Arc` clone of the block currently being persisted, if any.
    pub fn persisting_block_arc(&self) -> Option<Arc<Block>> {
        self.persisting_block.as_ref().map(Arc::clone)
    }
    /// Returns the block currently being persisted, or an error if none.
    pub fn get_persisting_block(&self) -> Result<Block> {
        self.persisting_block()
            .cloned()
            .ok_or_else(|| Error::native_contract("No persisting block available"))
    }
    /// Computes the active hardfork bitmask at `persisting` using the same
    /// configuration/Policy resolution as [`Self::is_hardfork_enabled_at`].
    pub(super) fn compute_hardfork_mask(&self, persisting: u32) -> u32 {
        let policy_backed = self.config_hardfork_policy_backed_at(persisting);
        let mut bits = 0u32;
        for hf in Hardfork::ALL {
            let height = if policy_backed || !hf.is_config_managed() {
                self.policy_hardfork_height(hf)
            } else {
                self.configured_hardfork_heights[usize::from(hf.index())]
            };
            if height.is_some_and(|height| persisting >= height) {
                bits |= 1u32 << hf.index();
            }
        }
        bits
    }
    /// Returns the cached active hardfork bitmask for the current persisting index.
    #[inline]
    pub(super) fn active_hardfork_mask(&self) -> u32 {
        const _: () = assert!(Hardfork::COUNT <= 32);
        if self.persisting_block.is_some() {
            *self
                .cached_hardfork_mask
                .get_or_init(|| self.compute_hardfork_mask(self.persisting_index()))
        } else {
            self.compute_hardfork_mask(self.persisting_index())
        }
    }
    /// Checks if a hardfork is enabled at the current block height.
    #[inline]
    pub fn is_hardfork_enabled(&self, hardfork: Hardfork) -> bool {
        if self.persisting_block.is_some() {
            let mask = self.active_hardfork_mask();
            return (mask & (1u32 << hardfork.index())) != 0;
        }
        self.is_hardfork_enabled_at(hardfork, self.persisting_index())
    }
    /// Returns the index of the block this engine executes against.
    ///
    /// Mirrors C# `ApplicationEngine.GetPersistingIndex()`: the block being
    /// persisted when there is one, otherwise the block after the snapshot's
    /// latest persisted one (`Ledger.CurrentIndex` already reports a persisted
    /// block, so the *persisting* index is one higher).
    pub fn persisting_index(&self) -> u32 {
        if let Some(block) = self.persisting_block.as_ref() {
            return block.header.index();
        }
        self.native_state_reader
            .current_index(self.snapshot_cache.as_ref())
            .unwrap_or(0)
            .saturating_add(1)
    }
    /// Returns `true` when configuration-managed hardforks resolve through
    /// Policy storage at `index` (`LastConfigManagedHardfork` enabled before `index`).
    #[inline]
    fn config_hardfork_policy_backed_at(&self, index: u32) -> bool {
        index > 0
            && self.configured_hardfork_heights[usize::from(Hardfork::LAST_CONFIG_MANAGED.index())]
                .is_some_and(|height| index > height)
    }
    /// Checks if a hardfork is enabled at an explicit block height.
    ///
    /// Mirrors C# `PolicyContract.IsHardforkEnabled(settings, snapshot, hf, index)`:
    /// hardforks up to `ProtocolSettings.LastConfigManagedHardfork` are read from
    /// `ProtocolSettings` until that hardfork itself is enabled on chain, after
    /// which they come from Policy storage; later hardforks are only ever
    /// activated on chain through `Policy.activateHardfork`.
    /// Returns the effective activation height of `hardfork` at an explicit block `index`.
    pub fn hardfork_activation_height_at(&self, hardfork: Hardfork, index: u32) -> Option<u32> {
        let from_policy =
            !hardfork.is_config_managed() || self.config_hardfork_policy_backed_at(index);
        if !from_policy {
            return self.configured_hardfork_heights[usize::from(hardfork.index())];
        }
        self.policy_hardfork_height(hardfork)
    }
    /// Returns the effective activation height of `hardfork` at the current persisting index.
    pub fn hardfork_activation_height(&self, hardfork: Hardfork) -> Option<u32> {
        self.hardfork_activation_height_at(hardfork, self.persisting_index())
    }
    /// Returns `true` if `block_height == 0` or any hardfork activates at `block_height`.
    #[inline]
    pub fn has_hardfork_activation_at(&self, block_height: u32) -> bool {
        if block_height == 0 {
            return true;
        }
        let policy_backed = self.config_hardfork_policy_backed_at(block_height);
        for hf in Hardfork::ALL {
            let height = if policy_backed || !hf.is_config_managed() {
                self.policy_hardfork_height(hf)
            } else {
                self.configured_hardfork_heights[usize::from(hf.index())]
            };
            if height == Some(block_height) {
                return true;
            }
        }
        false
    }

    /// Returns `true` if `hardfork` is active at block `index`.
    pub fn is_hardfork_enabled_at(&self, hardfork: Hardfork, index: u32) -> bool {
        self.hardfork_activation_height_at(hardfork, index)
            .is_some_and(|height| index >= height)
    }
    /// Returns the Policy hardfork height table, building it at most once per
    /// engine and sharing it across blocks until a Policy storage write clears
    /// the shared entry.
    fn policy_hardfork_heights_table(&self) -> &[Option<u32>; Hardfork::COUNT] {
        self.policy_hardfork_heights.get_or_init(|| {
            let policy_id = self.policy_contract_id;
            let store_generation = self.snapshot_cache.store_generation();
            let index = self.persisting_index();
            let policy_backed_config = self.config_hardfork_policy_backed_at(index);
            let can_cache = store_generation > 0
                && !self.native_fee_cache_dirty
                && self.snapshot_cache.has_backing_store()
                && !self.snapshot_cache.has_pending_contract_writes(policy_id);
            if can_cache
                && let Some(cached) = self
                    .native_contract_cache
                    .lock()
                    .policy_hardfork_heights(policy_backed_config)
            {
                return cached;
            }
            let mut heights = [None; Hardfork::COUNT];
            let hardforks: &[Hardfork] = if policy_backed_config {
                &Hardfork::ALL
            } else {
                policy_only_hardforks()
            };
            if let Ok(entries) = self
                .native_state_reader
                .policy_hardfork_heights_for(self.snapshot_cache.as_ref(), hardforks)
            {
                for (hardfork, height) in entries {
                    heights[usize::from(hardfork.index())] = Some(height);
                }
            }
            if can_cache {
                self.native_contract_cache
                    .lock()
                    .cache_policy_hardfork_heights(policy_backed_config, heights);
            }
            heights
        })
    }
    /// Returns the on-chain Policy activation height of a hardfork.
    fn policy_hardfork_height(&self, hardfork: Hardfork) -> Option<u32> {
        self.policy_hardfork_heights_table()[usize::from(hardfork.index())]
    }
    /// Returns the trigger type for this execution.
    pub fn trigger_type(&self) -> TriggerType {
        self.trigger
    }
    /// Returns the trigger type (alias for trigger_type).
    pub fn trigger(&self) -> TriggerType {
        self.trigger
    }
    /// Returns the total GAS consumed during execution, in datoshi.
    pub fn gas_consumed(&self) -> i64 {
        let scale = i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        let consumed = self.gas_consumed.saturating_add(scale - 1) / scale;
        if consumed > i128::from(i64::MAX) {
            return (self.fee_amount / scale).clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                as i64;
        }
        consumed.max(i128::from(i64::MIN)) as i64
    }
    /// Returns the total fee consumed during execution, in datoshi.
    ///
    /// Matches C# `ApplicationEngine.FeeConsumed`, which divides the femtoGAS
    /// counter by `FeeFactor * OpcodePriceMultiplier` and rounds up.
    pub fn fee_consumed(&self) -> i64 {
        let scale = i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        let consumed = self.fee_consumed.saturating_add(scale - 1) / scale;
        if consumed > i128::from(i64::MAX) {
            return (self.fee_amount / scale).clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                as i64;
        }
        consumed.max(i128::from(i64::MIN)) as i64
    }
    /// Returns the raw execution fee factor (scaled into picoGAS units)
    /// cached from the Policy contract.
    #[must_use]
    pub const fn exec_fee_factor_raw(&self) -> u32 {
        self.exec_fee_factor
    }
    /// Returns the current storage price (datoshi per byte) cached from the Policy contract.
    pub fn storage_price(&self) -> u32 {
        self.storage_price
    }
    /// Returns the fault exception message if execution halted with an error.
    pub fn fault_exception(&self) -> Option<&str> {
        self.fault_exception.as_deref()
    }
    /// Returns the VM result stack left after execution.
    pub fn result_stack(&self) -> &EvaluationStack {
        self.vm_engine.engine().result_stack()
    }
    /// Returns a lock guard over the evaluation stack of the current execution context, if any.
    pub fn current_evaluation_stack(&self) -> Option<parking_lot::MutexGuard<'_, EvaluationStack>> {
        self.vm_engine
            .engine()
            .current_context()
            .map(|ctx| ctx.evaluation_stack())
    }
    /// Returns the protocol settings used by this engine.
    pub fn protocol_settings(&self) -> &ProtocolSettings {
        self.protocol_settings.as_ref()
    }
    /// Returns the script container being executed, if any.
    pub fn script_container(&self) -> Option<&Arc<dyn Verifiable>> {
        self.script_container.as_ref()
    }
    /// Returns the VM execution limits (stack size, item size, etc.).
    pub fn execution_limits(&self) -> &ExecutionEngineLimits {
        &self.cached_limits
    }
    /// Replaces the VM execution limits for this engine.
    ///
    /// Intended for service-level budgets (RPC admission, probes) that must cap
    /// [`ExecutionEngineLimits::max_instructions`], and for tests that observe
    /// resource accounting. Derive the new value from [`Self::execution_limits`]
    /// so the hardfork-selected semantics selected at construction survive, and
    /// never call this mid-execution.
    pub fn set_execution_limits(&mut self, limits: ExecutionEngineLimits) {
        self.vm_engine.engine_mut().set_limits(limits);
        self.cached_limits = limits;
    }
    /// Returns how many instructions this engine has executed so far.
    ///
    /// Both the canonical interpreter loop and direct native dispatch charge
    /// this counter, so it is the cross-strategy resource-accounting witness.
    pub fn instructions_executed(&self) -> u64 {
        self.vm_engine.engine().instructions_executed
    }
    /// Returns the manifest name of the contract with the given hash,
    /// falling back to the native contract's name.
    pub fn contract_display_name(&self, hash: &UInt160) -> Option<String> {
        if let Some(contract) = self.contracts.get(hash) {
            return Some(contract.manifest.name.clone());
        }
        self.native_registry
            .get(hash)
            .map(|native| native.name().to_string())
    }
    /// Returns true if the given hash belongs to a native contract (even if inactive).
    pub fn is_native_contract_hash(&self, hash: &UInt160) -> bool {
        self.native_registry.is_native(hash)
    }
    /// Registers an additional native contract on this engine.
    ///
    /// The standard registry only contains the 11 C# v3.10.1 native contracts;
    /// non-protocol contracts (or test doubles) can be injected here without
    /// polluting `NativeRegistry::register_standard_contracts`.
    pub fn register_native_contract(&mut self, contract: std::sync::Arc<dyn NativeContract>) {
        self.native_registry.register(contract);
    }
    /// Records a log event and notifies the attached runtime context.
    pub fn push_log(&mut self, event: LogEventArgs) {
        const MAX_RETAINED_LOGS: usize = 4_096;

        if let Some(context) = self.event_observer.as_ref() {
            context.notify_application_log(self, &event);
        }
        self.record_rw_log(&event.script_hash, &event.message);
        if self.logs.len() < MAX_RETAINED_LOGS {
            self.logs.push(event);
        }
    }
    /// Records a notification event and notifies the attached runtime context.
    pub fn push_notification(&mut self, event: NotifyEventArgs) {
        if let Some(context) = self.event_observer.as_ref() {
            context.notify_application_notify(self, &event);
        }
        self.record_rw_notification(&event.script_hash, &event.event_name);
        self.notifications.push(event);
    }
    /// Returns all notification events emitted during execution.
    pub fn notifications(&self) -> &[NotifyEventArgs] {
        &self.notifications
    }
    /// Returns all log events emitted during execution.
    pub fn logs(&self) -> &[LogEventArgs] {
        &self.logs
    }
    /// Moves the accumulated notifications out of the engine.
    pub fn take_notifications(&mut self) -> Vec<NotifyEventArgs> {
        std::mem::take(&mut self.notifications)
    }
    /// Moves the accumulated logs out of the engine.
    pub fn take_logs(&mut self) -> Vec<LogEventArgs> {
        std::mem::take(&mut self.logs)
    }
    /// Moves the VM result stack items out of the engine.
    pub fn take_result_stack(&mut self) -> Vec<neo_vm::StackItem> {
        self.vm_engine.engine_mut().result_stack_mut().take_items()
    }
    /// Sets the event-only observer used for logging/notify callbacks.
    pub fn set_event_observer(&mut self, observer: Option<Arc<dyn EngineEventObserver>>) {
        self.event_observer = observer;
    }
    /// Attaches an observability-only profiler. `None` keeps the normal path free
    /// of per-syscall clock reads and aggregation.
    pub fn set_profiler(&mut self, profiler: Option<Arc<dyn ApplicationEngineProfiler>>) {
        self.profiler = profiler;
    }
    /// Attaches the composition-specific chain adapter to this engine only.
    pub fn attach_chain_queries(&mut self, queries: Arc<dyn NativeChainQueries>) {
        self.chain_queries = Some(queries);
    }
    /// Returns this engine to provider-free native chain fallbacks.
    pub fn detach_chain_queries(&mut self) {
        self.chain_queries = None;
    }
    /// Clones this engine's adapter handle without consulting global state.
    pub fn chain_queries(&self) -> Option<Arc<dyn NativeChainQueries>> {
        self.chain_queries.clone()
    }
    /// Returns how many times the script with the given hash has been invoked.
    pub fn get_invocation_counter(&self, script_hash: &UInt160) -> u32 {
        self.invocation_counter
            .get(script_hash)
            .copied()
            .unwrap_or(0)
    }
    pub(super) fn increment_invocation_counter(&mut self, script_hash: &UInt160) -> u32 {
        let counter = self.invocation_counter.entry(*script_hash).or_insert(0);
        *counter = counter.saturating_add(1);
        *counter
    }
    pub(super) fn native_contract_cache(&self) -> Arc<Mutex<NativeContractsCache>> {
        Arc::clone(&self.native_contract_cache)
    }
    /// Returns a shareable handle to the native-contract metadata cache.
    pub fn native_contract_cache_handle(&self) -> Arc<Mutex<NativeContractsCache>> {
        Arc::clone(&self.native_contract_cache)
    }

    /// Reuses immutable native ABI metadata across engines. Method activation
    /// is still evaluated against each engine's settings and block height.
    /// This must be called before any native dispatch on the new engine.
    #[doc(hidden)]
    pub fn with_native_contract_cache_handle(
        mut self,
        cache: Arc<Mutex<NativeContractsCache>>,
    ) -> Self {
        self.native_contract_cache = cache;
        self
    }
    /// Returns a snapshot (clone) of the deployed contract states known to this engine.
    pub fn contracts_snapshot(&self) -> HashMap<UInt160, ContractState> {
        self.contracts
            .iter()
            .map(|(hash, state)| (*hash, (**state).clone()))
            .collect()
    }
    /// Returns a cheap snapshot with shared contract states.
    ///
    /// Public for profiling; normal callers should use [`Self::contracts_snapshot`].
    #[doc(hidden)]
    pub fn contracts_shared_snapshot(&self) -> HashMap<UInt160, Arc<ContractState>> {
        self.contracts.clone()
    }
    /// Returns a clone of the current snapshot cache.
    pub fn snapshot_cache(&self) -> Arc<PersistenceDataCache> {
        Arc::clone(&self.snapshot_cache)
    }
    /// Returns the execution's original snapshot rather than a nested call snapshot.
    pub fn original_snapshot_cache(&self) -> Arc<PersistenceDataCache> {
        Arc::clone(&self.original_snapshot_cache)
    }
    pub(super) fn policy_contract(&self) -> Option<Arc<dyn NativeContract>> {
        self.native_registry.get(&self.policy_hash)
    }
    /// Invalidates shared native-contract caches whose entries depend on a
    /// native contract storage write performed through this engine.
    #[inline]
    pub(super) fn invalidate_shared_cache_for_native_write(&mut self, contract_id: i32) {
        if contract_id == self.policy_contract_id {
            self.native_fee_cache_dirty = true;
            self.native_fee_whitelist.clear();
            self.native_blocked_accounts.clear();
            let mut cache = self.native_contract_cache.lock();
            cache.invalidate_fee_whitelist();
            cache.invalidate_policy_hardfork_heights();
        } else if contract_id == Self::CONTRACT_MANAGEMENT_ID {
            self.native_fee_cache_dirty = true;
            self.contract_query_results.clear();
            self.native_fee_whitelist.clear();
            let mut cache = self.native_contract_cache.lock();
            cache.invalidate_contract_states();
            cache.invalidate_contract_management_defaults();
        }
    }
    /// Returns the ordered native interfaces attached to this engine.
    pub fn native_contracts(&self) -> Vec<Arc<dyn NativeContract>> {
        self.native_registry.contracts().collect()
    }
    pub(super) fn get_contract(&self, hash: &UInt160) -> Option<&ContractState> {
        self.contracts.get(hash).map(Arc::as_ref)
    }
    /// Extracts all storage changes from the execution as raw key-value pairs.
    ///
    /// This method returns the state changes accumulated during contract execution,
    /// which can be used for state root calculation via MPT trie.
    ///
    /// # Returns
    /// A vector of tuples where:
    /// - First element: serialized storage key bytes (contract_id + key_suffix)
    /// - Second element: `Some(value_bytes)` for additions/updates, `None` for deletions
    ///
    /// # Example
    /// ```ignore
    /// let engine = ApplicationEngine::new(...)?;
    /// engine.execute();
    /// let changes = engine.extract_storage_changes();
    /// for (key_bytes, value_opt) in changes {
    ///     // Process state changes for state root calculation
    /// }
    /// ```
    pub fn extract_storage_changes(&self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        self.snapshot_cache.extract_raw_changes()
    }
    /// Returns the number of pending storage changes.
    pub fn pending_storage_change_count(&self) -> usize {
        self.snapshot_cache.pending_change_count()
    }
    /// Returns true if there are any pending storage changes.
    pub fn has_pending_storage_changes(&self) -> bool {
        self.snapshot_cache.has_pending_changes()
    }
}
