use super::*;
impl ApplicationEngine {
    /// Loads a raw script into the VM, configuring call flags and optional script hash.
    pub fn load_script(
        &mut self,
        script: Vec<u8>,
        call_flags: CallFlags,
        script_hash: Option<UInt160>,
    ) -> Result<()> {
        // Match Neo N3/C# semantics: scripts loaded by the host return all
        // evaluation stack items (`rvcount = -1`) so that witness invocation
        // scripts can pass parameters to verification scripts and invocation
        // results are preserved on `ResultStack`.
        let _context = self.load_script_with_state(script, -1, 0, move |state| {
            state.call_flags = call_flags;
            if let Some(hash) = script_hash {
                state.script_hash = Some(hash);
            }
        })?;
        Ok(())
    }
    /// Loads a contract method into the VM using the provided descriptor.
    pub fn load_contract_method(
        &mut self,
        contract: ContractState,
        method: ContractMethodDescriptor,
        call_flags: CallFlags,
    ) -> Result<()> {
        self.load_contract_method_arc(Arc::new(contract), &method, call_flags)
    }

    /// Loads a contract method from a shared [`Arc<ContractState>`] without cloning
    /// the contract record.
    pub fn load_contract_method_arc(
        &mut self,
        contract: Arc<ContractState>,
        method: &ContractMethodDescriptor,
        call_flags: CallFlags,
    ) -> Result<()> {
        let has_return_value = method.return_type != ContractParameterType::Void;
        let previous_context = self.vm_engine.engine().current_context().cloned();
        let previous_hash = if let Some(ref ctx) = previous_context {
            let state_arc =
                ctx.get_state_with_factory::<ExecutionContextState, _>(ExecutionContextState::new);
            let hash_from_state = state_arc.lock().script_hash;
            Some(
                hash_from_state
                    .or_else(|| UInt160::from_bytes(&ctx.script_hash()).ok())
                    .ok_or_else(|| {
                        Error::invalid_operation("Invalid script hash in execution context")
                    })?,
            )
        } else {
            None
        };
        let param_count = method.parameters.len();
        self.load_contract_context(
            contract,
            method,
            call_flags,
            param_count,
            previous_context,
            previous_hash,
            has_return_value,
            false,
        )?;
        Ok(())
    }

    /// Resolves a deployed contract from the global `ContractMetadataCache` first,
    /// avoiding repeated NEF CRC32 verification and manifest deserialization on
    /// custom-contract witness verification.
    #[cfg(feature = "ledger")]
    pub(crate) fn resolve_deployed_contract_cached(
        &mut self,
        snapshot: &PersistenceDataCache,
        hash: &UInt160,
    ) -> Result<Option<Arc<ContractState>>> {
        if let Some(contract) = self.cached_contract_metadata(hash) {
            return Ok(Some(contract));
        }
        let Some(contract) = self.native_state_reader.contract(snapshot, hash)? else {
            return Ok(None);
        };
        let contract = Arc::new(contract);
        self.cache_committed_contract(*hash, Arc::clone(&contract));
        Ok(Some(contract))
    }
    pub(super) fn capture_fault_exception_from_vm(&mut self) {
        // C# `ApplicationEngine.OnFault` clears all accumulated notifications.
        self.notifications.clear();
        self.logs.clear();
        if self.fault_exception.is_some() {
            return;
        }
        if let Some(message) = Self::extract_fault_exception_message(self.vm_engine.engine()) {
            self.fault_exception = Some(message);
        }
    }

    pub(super) fn capture_fault_exception_from_vm_with_engine(&mut self, engine: &ExecutionEngine) {
        self.notifications.clear();
        self.logs.clear();
        if self.fault_exception.is_some() {
            return;
        }
        if let Some(message) = Self::extract_fault_exception_message(engine) {
            self.fault_exception = Some(message);
        }
    }

    fn extract_fault_exception_message(engine: &ExecutionEngine) -> Option<String> {
        let exception = engine.uncaught_exception()?;
        let bytes = match exception {
            StackItem::ByteString(bytes) => Some(bytes.clone()),
            StackItem::Array(array) => match array.items().first() {
                Some(StackItem::ByteString(bytes)) => Some(bytes.clone()),
                _ => None,
            },
            _ => None,
        };
        let mut message = if engine.has_unhandled_vm_exception() {
            "An unhandled exception wasThrown.".to_string()
        } else {
            String::new()
        };
        if let Some(bytes) = bytes {
            if !message.is_empty() {
                message.push(' ');
            }
            message.push_str(&String::from_utf8_lossy(&bytes));
        }
        if message.is_empty() {
            message = format!("{exception:?}");
        }
        Some(message)
    }
    /// Sets or clears the optional wall-clock deadline for non-replay entry paths
    /// (RPC trial invocation, MemPool custom-contract witness verification).
    /// Must remain `None` during deterministic block execution and replay.
    #[inline]
    pub fn set_execution_deadline(&mut self, deadline: Option<std::time::Instant>) {
        let mut vm = self.vm_engine.take();
        vm.set_execution_deadline(deadline);
        self.vm_engine.restore(vm);
    }

    /// Returns the active wall-clock execution deadline, if any.
    #[inline]
    #[must_use]
    pub fn execution_deadline(&mut self) -> Option<std::time::Instant> {
        let vm = self.vm_engine.take();
        let deadline = vm.execution_deadline();
        self.vm_engine.restore(vm);
        deadline
    }

    /// Reports a VM deadline fault without inspecting contract-supplied text.
    #[inline]
    #[must_use]
    pub fn execution_timed_out(&self) -> bool {
        self.vm_engine.engine().execution_timed_out()
    }

    /// Executes the loaded scripts until the VM halts or faults, returning the resulting VM state.
    ///
    /// This mirrors the C# engine behaviour used by RPC invocation endpoints: callers can inspect
    /// `state()` / `fault_exception()` even when execution faults.
    pub fn execute_allow_fault(&mut self) -> VMState {
        let state = {
            let mut vm = self.vm_engine.take();
            self.sync_cached_vm_state(&vm);
            let vm_state = vm.execute_with_host(self);
            self.sync_cached_vm_state(&vm);
            self.vm_engine.restore(vm);
            vm_state
        };
        if state == VMState::FAULT {
            self.capture_fault_exception_from_vm();
        }
        state
    }

    /// Executes exactly one NeoVM instruction with `self` wired as `InteropHost`,
    /// returning the updated [`VMState`]. Used by differential trace diagnostics.
    pub fn step_one_instruction(&mut self) -> VMState {
        let current = self.vm_engine.engine().state();
        if current == VMState::HALT || current == VMState::FAULT {
            if current == VMState::FAULT {
                self.capture_fault_exception_from_vm();
            }
            return current;
        }
        let state = {
            let mut vm = self.vm_engine.take();
            self.sync_cached_vm_state(&vm);
            if let Err(err) = vm.execute_next_with_host(Some(self)) {
                self.set_fault_exception(err.to_string());
                vm.set_state(VMState::FAULT);
            }
            let st = vm.state();
            self.sync_cached_vm_state(&vm);
            self.vm_engine.restore(vm);
            st
        };
        if state == VMState::FAULT {
            self.capture_fault_exception_from_vm();
        }
        state
    }
    /// Executes instructions until the invocation stack depth returns to `target_depth`
    /// or the VM halts/faults. Intended for native contract helpers that need to run
    /// a nested contract call synchronously.
    pub fn execute_until_invocation_stack_depth(&mut self, target_depth: usize) -> VMState {
        let current = self.vm_engine.engine().state();
        if current == VMState::HALT || current == VMState::FAULT {
            if current == VMState::FAULT {
                self.capture_fault_exception_from_vm();
            }
            current
        } else if self.vm_engine.engine().invocation_stack().len() <= target_depth {
            current
        } else {
            let mut vm = self.vm_engine.take();
            self.sync_cached_vm_state(&vm);
            let state = vm.execute_until_invocation_stack_depth_with_host(self, target_depth);
            self.sync_cached_vm_state(&vm);
            self.vm_engine.restore(vm);
            if state == VMState::FAULT {
                self.capture_fault_exception_from_vm();
            }
            state
        }
    }
    /// Executes instructions using an already-borrowed `vm` until `HALT`, `FAULT`,
    /// or `vm.invocation_stack().len() <= target_depth` (safe re-entrant native calls).
    pub(crate) fn execute_until_invocation_stack_depth_with_vm(
        &mut self,
        vm: &mut ExecutionEngine,
        target_depth: usize,
    ) -> VMState {
        self.sync_cached_vm_state(vm);
        let state = vm.execute_until_invocation_stack_depth_with_host(self, target_depth);
        self.sync_cached_vm_state(vm);
        if state == VMState::FAULT {
            self.capture_fault_exception_from_vm_with_engine(vm);
        }
        state
    }
    /// Executes the loaded scripts until the VM halts or faults.
    pub fn execute(&mut self) -> Result<()> {
        let state = self.execute_allow_fault();
        if state == VMState::FAULT {
            let message = self
                .fault_exception()
                .unwrap_or("VM execution faulted during script verification");
            return Err(Error::invalid_operation(message.to_string()));
        }
        Ok(())
    }
    /// Adds gas to the consumed amount
    pub fn add_gas(&mut self, amount: i64) -> Result<()> {
        self.add_fee_datoshi(amount)
    }
    /// Emit a notification event.
    ///
    /// OnPersist and PostPersist have no transaction container. The event is
    /// still recorded, matching C# `ApplicationEngine.SendNotification`.
    pub fn emit_notification(
        &mut self,
        script_hash: &UInt160,
        event_name: impl Into<std::borrow::Cow<'static, str>>,
        state: &[Vec<u8>],
    ) -> Result<()> {
        let state_items = state
            .iter()
            .cloned()
            .map(StackItem::from_byte_string)
            .collect::<Vec<_>>();
        self.send_notification(*script_hash, event_name, state_items)
            .map_err(Error::invalid_operation)
    }
    /// Check if committee witness is present
    ///
    /// # Security
    /// This method verifies that the current execution context has a valid
    /// witness from the committee multi-signature address. This is required
    /// for administrative operations like setting gas per block, register price,
    /// minimum deployment fee, etc.
    ///
    /// The committee address is computed from the current committee members
    /// (or standby committee if not yet initialized) using a multi-signature
    /// script requiring majority approval.
    pub fn check_committee_witness(&self) -> Result<bool> {
        // SECURITY FIX: Previously this just called container.verify() which
        // always returned true. Now we properly verify against the committee
        // multi-signature address.
        // Get the committee multi-signature address
        // This computes the script hash from committee public keys with M-of-N threshold
        let committee_address = self
            .native_registry
            .get_by_name("NeoToken")
            .and_then(|native| {
                native.committee_address(self.protocol_settings(), self.snapshot_cache.as_ref())
            })
            .ok_or_else(|| {
                Error::native_contract("Committee witness provider is not registered")
            })?;
        // Verify that the committee address has witnessed this execution
        // This checks if the transaction signers include the committee multi-sig
        self.check_witness_hash(&committee_address)
    }
    /// Clears all storage items belonging to `contract_id`.
    pub fn clear_contract_storage_by_id(&mut self, contract_id: i32) -> Result<()> {
        let search_prefix = StorageKey::new(contract_id, Vec::new());
        // Wiping a contract range both scans it and writes every entry inside,
        // so record the range as well as the keys that existed right now.
        self.record_rw_prefix_read(contract_id, &[]);
        let snapshot = Arc::clone(&self.snapshot_cache);
        let mut had_keys = false;
        for (key, _) in snapshot.find(Some(&search_prefix), SeekDirection::Forward) {
            had_keys = true;
            self.record_rw_storage_write_key(&key);
            snapshot.delete(&key);
        }
        if had_keys {
            self.invalidate_shared_cache_for_native_write(contract_id);
        }
        Ok(())
    }
    /// Clear all storage for a contract
    pub fn clear_contract_storage(&mut self, contract_hash: &UInt160) -> Result<()> {
        let Some(contract_id) = self.get_contract_id_by_hash(contract_hash) else {
            return Ok(());
        };
        self.clear_contract_storage_by_id(contract_id)
    }
    /// Gets the storage context for the current contract (matches C# GetStorageContext exactly).
    pub fn get_storage_context(&self) -> Result<StorageContext> {
        // 1. Get current contract hash
        let contract_hash = self
            .current_script_hash
            .ok_or_else(|| Error::invalid_operation("No current contract"))?;
        // 2. Reuse the per-frame contract-id cache and engine contract map;
        //    deserializing ContractState on every Storage.GetContext is expensive.
        let contract_id = match self.current_contract_id_cache.get() {
            Some((cached_hash, id)) if cached_hash == contract_hash => id,
            _ => {
                let id = if let Some(contract) = self.contracts.get(&contract_hash) {
                    contract.id
                } else if let Some(contract) = self.cached_contract_metadata(&contract_hash) {
                    contract.id
                } else {
                    self.native_state_reader
                        .contract(self.snapshot_cache.as_ref(), &contract_hash)?
                        .ok_or_else(|| {
                            Error::not_found(format!("Contract not found: {contract_hash}"))
                        })?
                        .id
                };
                self.current_contract_id_cache
                    .set(Some((contract_hash, id)));
                id
            }
        };
        // 3. Create storage context (matches C# StorageContext creation)
        Ok(StorageContext {
            id: contract_id,
            is_read_only: false,
        })
    }
    /// Gets a read-only storage context (matches C# GetReadOnlyContext exactly).
    pub fn get_read_only_storage_context(&self) -> Result<StorageContext> {
        let mut context = self.get_storage_context()?;
        context.is_read_only = true;
        Ok(context)
    }
    /// Converts a storage context to read-only (matches C# AsReadOnly exactly).
    pub fn as_read_only_storage_context(&self, context: StorageContext) -> StorageContext {
        StorageContext {
            id: context.id,
            is_read_only: true,
        }
    }
    /// Finds storage entries with options (matches C# Find method exactly).
    pub fn find_storage_entries(
        &self,
        context: &StorageContext,
        prefix: &[u8],
        options: FindOptions,
    ) -> Result<StorageIterator, String> {
        self.find_storage_entries_owned(context, prefix.to_vec(), options)
    }

    pub(super) fn find_storage_entries_owned(
        &self,
        context: &StorageContext,
        prefix: Vec<u8>,
        options: FindOptions,
    ) -> Result<StorageIterator, String> {
        self.validate_find_options(options)?;
        self.promote_reads_for_storage_iterator();
        let direction = if options.contains(FindOptions::Backwards) {
            SeekDirection::Backward
        } else {
            SeekDirection::Forward
        };
        Ok(StorageIterator::new_lazy(
            Arc::clone(&self.snapshot_cache),
            context.id,
            prefix,
            None,
            direction,
            options,
        ))
    }
    /// Finds storage entries with a prefix, starting at `prefix + start`
    /// inclusive (matches C# v3.11.2 `FindWithStart`, active since `HF_Huyao`).
    ///
    /// C# seeks from `prefixKey + start` and bounds the ordered scan with
    /// `TakeWhile(StartsWith(prefixKey))`. The cache's `find` already returns
    /// the ordered prefix range, so an inclusive-cursor filter over the id
    /// relative suffix selects the same entries in both directions.
    pub fn find_storage_entries_with_start(
        &self,
        context: &StorageContext,
        prefix: &[u8],
        start: &[u8],
        options: FindOptions,
    ) -> Result<StorageIterator, String> {
        self.validate_find_options(options)?;
        self.promote_reads_for_storage_iterator();
        let start_suffix = [prefix, start].concat();
        let direction = if options.contains(FindOptions::Backwards) {
            SeekDirection::Backward
        } else {
            SeekDirection::Forward
        };
        Ok(StorageIterator::new_lazy(
            Arc::clone(&self.snapshot_cache),
            context.id,
            prefix.to_vec(),
            Some(start_suffix),
            direction,
            options,
        ))
    }
    /// Gets the storage price from the policy contract (matches C# StoragePrice property).
    pub(super) fn get_storage_price(&mut self) -> usize {
        self.storage_price as usize
    }
    /// Lowers the work allowance for an RPC dry run without changing the
    /// transaction budget visible to `System.Runtime.GasLeft`. Call before
    /// loading the script. Returns whether the local cap reduced the allowance.
    pub fn cap_rpc_execution_gas(&mut self, cap: i64) -> bool {
        let scale = i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        let allowance = i128::from(cap.max(0)) * scale;
        if allowance >= self.fee_amount {
            return false;
        }
        self.fee_amount = allowance;
        true
    }

    /// Returns remaining gas in datoshi (matches C# `GasLeft`).
    pub fn gas_left(&self) -> i64 {
        let scale = i128::from(FEE_FACTOR) * i128::from(OPCODE_PRICE_MULTIPLIER);
        let budget = i128::from(self.gas_limit) * scale;
        if self.fee_consumed >= budget {
            return 0;
        }
        ((budget - self.fee_consumed) / scale).min(i128::from(i64::MAX)) as i64
    }
    pub(crate) fn nonce_bytes(&self) -> &[u8; 16] {
        &self.nonce_data
    }
    pub(crate) fn set_nonce_bytes(&mut self, value: [u8; 16]) {
        self.nonce_data = value;
    }
    pub(crate) fn random_counter(&self) -> u32 {
        self.random_times
    }
    pub(crate) fn increment_random_counter(&mut self) {
        self.random_times = self.random_times.wrapping_add(1);
    }
}
