//! ApplicationEngine.Runtime - matches C# Neo.SmartContract.ApplicationEngine.Runtime.cs exactly
use super::helper::{
    vm_peek_is_null, vm_pop, vm_pop_array, vm_pop_array_with_kind_and_id, vm_pop_bytes,
    vm_pop_integer, vm_push, vm_push_array, vm_push_boolean, vm_push_bytes, vm_push_integer,
    vm_push_null, vm_push_string,
};
use super::*;
use crate::manifest::ContractParameterDefinition;
use crate::protocol_projection::{signer_to_stack_item, transaction_to_stack_item};
use neo_primitives::constants::ADDRESS_SIZE;
use neo_vm::StackItemType;
use num_bigint::{BigInt, Sign};
use std::string::String as StdString;
impl ApplicationEngine {
    /// Gets the platform name
    pub fn runtime_platform(&mut self) -> Result<(), String> {
        self.push_string("NEO".to_string())
    }
    /// Gets the trigger type
    pub fn runtime_get_trigger(&mut self) -> Result<(), String> {
        self.push_integer(i64::from(self.trigger_type().bits()))
    }
    /// Gets the network magic number
    pub fn runtime_get_network(&mut self) -> Result<(), String> {
        self.push_integer(self.protocol_settings().network as i64)
    }
    /// Gets the address version of the current network
    pub fn runtime_get_address_version(&mut self) -> Result<(), String> {
        self.push_integer(self.protocol_settings().address_version as i64)
    }
    /// Gets the current block time
    pub fn runtime_get_time(&mut self) -> Result<(), String> {
        let time = self.get_current_block_time()?;
        let big = BigInt::from(time);
        self.push(StackItem::from_int(big)).map_err(|e| e.clone())
    }
    /// Gets the script container
    pub fn runtime_get_script_container(&mut self) -> Result<(), String> {
        let container = self
            .get_script_container()
            .cloned()
            .ok_or_else(|| "No script container".to_string())?;
        if let Some(transaction) = container.as_any().downcast_ref::<Transaction>() {
            self.push(transaction_to_stack_item(transaction).map_err(|e| e.to_string())?)
        } else {
            Err("Script container does not implement Interoperable".to_string())
        }
    }
    /// Loads a script at runtime (matches C# RuntimeLoadScript).
    pub fn runtime_load_script(
        &mut self,
        script: Vec<u8>,
        call_flags: CallFlags,
        args: Vec<StackItem>,
    ) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let result = self.runtime_load_script_with_vm(&mut vm, script, call_flags, args);
        self.sync_cached_vm_state(&vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_load_script_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
        script: Vec<u8>,
        call_flags: CallFlags,
        args: Vec<StackItem>,
    ) -> Result<(), String> {
        if call_flags.bits() & !CallFlags::ALL.bits() != 0 {
            return Err(format!("Invalid call flags: {call_flags:?}"));
        }
        // C# v3.11.2: Huyao prices LoadScript per script byte on top of the
        // syscall's `[InteropPrice]` base.
        if self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let femto = op_code_prices_v1::LOAD_SCRIPT_PRICE_PER_BYTE
                .checked_mul(script.len() as i64)
                .and_then(|value| value.checked_mul(self.exec_fee_factor))
                .ok_or_else(|| "LoadScript fee overflow".to_string())?;
            self.add_femto_gas(femto, true).map_err(|e| e.to_string())?;
        }
        let calling_context = engine
            .current_context()
            .cloned()
            .ok_or_else(|| "No current execution context".to_string())?;
        let state_call_flags = self.get_current_call_flags().map_err(|e| e.to_string())?;
        let effective_flags = call_flags & state_call_flags & CallFlags::READ_ONLY;
        // C# Neo N3 validates dynamically loaded scripts in strict mode (`new Script(script, true)`).
        let parsed_script =
            neo_vm::Script::new(script, true).map_err(|e| format!("Invalid script: {e}"))?;
        self.load_shared_script_with_state_and_vm(
            engine,
            Arc::new(parsed_script),
            -1,
            0,
            move |state| {
                state.calling_context = Some(calling_context);
                state.call_flags = effective_flags;
                state.is_dynamic_call = true;
            },
        )
        .map_err(|e| e.to_string())?;
        for item in args.into_iter().rev() {
            vm_push(engine, item)?;
        }
        Ok(())
    }
    /// Gets the executing script hash
    pub fn runtime_get_executing_script_hash(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_get_executing_script_hash_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_get_executing_script_hash_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<(), String> {
        if let Some(hash) = self.current_script_hash() {
            vm_push_bytes(engine, hash.as_byte_slice().as_slice())
        } else {
            vm_push_null(engine)
        }
    }
    /// Gets the calling script hash
    pub fn runtime_get_calling_script_hash(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_get_calling_script_hash_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_get_calling_script_hash_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<(), String> {
        if let Some(hash) = self.get_calling_script_hash() {
            vm_push_bytes(engine, hash.as_byte_slice().as_slice())
        } else {
            vm_push_null(engine)
        }
    }
    /// Gets the entry script hash
    pub fn runtime_get_entry_script_hash(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_get_entry_script_hash_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_get_entry_script_hash_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<(), String> {
        if let Some(hash) = self.entry_script_hash() {
            vm_push_bytes(engine, hash.as_byte_slice().as_slice())
        } else {
            vm_push_null(engine)
        }
    }
    /// Checks witness
    pub fn runtime_check_witness(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_check_witness_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_check_witness_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<(), String> {
        let hash_or_pubkey = vm_pop_bytes(engine)?;
        // Check if it's a hash (20 bytes) or public key (33 bytes)
        let (result, rules_count) = match hash_or_pubkey.len() {
            20 => {
                let hash = UInt160::from_bytes(&hash_or_pubkey).map_err(|e| e.to_string())?;
                self.check_witness_internal_counted(&hash)
                    .map_err(|e| e.to_string())?
            }
            33 => {
                // Convert public key to hash (validates the curve point).
                let hash = self
                    .pubkey_to_hash(&hash_or_pubkey)
                    .map_err(|e| e.clone())?;
                self.check_witness_internal_counted(&hash)
                    .map_err(|e| e.to_string())?
            }
            _ => {
                return Err("Invalid hashOrPubkey length".to_string());
            }
        };
        // C# v3.11.2: Huyao prices each evaluated witness rule on top of the
        // syscall's `[InteropPrice]` base.
        if self.is_hardfork_enabled(Hardfork::HfHuyao) && rules_count > 0 {
            let femto = op_code_prices_v1::CHECK_WITNESS_PRICE_PER_RULE
                .checked_mul(rules_count)
                .and_then(|value| value.checked_mul(self.exec_fee_factor))
                .ok_or_else(|| "CheckWitness fee overflow".to_string())?;
            self.add_femto_gas(femto, true).map_err(|e| e.to_string())?;
        }
        vm_push_boolean(engine, result)
    }
    /// Gets invocation counter
    pub fn runtime_get_invocation_counter(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_get_invocation_counter_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_get_invocation_counter_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<(), String> {
        let hash = self.current_script_hash().ok_or("No current script")?;
        let counter = self.get_invocation_counter(&hash);
        vm_push_integer(engine, counter as i64)
    }
    /// Gets the next random number derived from VRF-like construction (matches C# GetRandom exactly).
    pub fn runtime_get_random(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_get_random_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_get_random_with_vm(&mut self, engine: &mut ExecutionEngine) -> Result<(), String> {
        let network = self.protocol_settings().network;
        let aspid_enabled = self.is_hardfork_enabled(Hardfork::HfAspidochelone);
        let buffer = if aspid_enabled {
            let seed = network.wrapping_add(self.random_counter());
            self.increment_random_counter();
            murmur128(self.nonce_bytes(), seed)
        } else {
            let bytes = murmur128(self.nonce_bytes(), network);
            self.set_nonce_bytes(bytes);
            bytes
        };
        // C# v3.9.1 ApplicationEngine.Runtime.cs:315-324:
        // HF_Aspidochelone enabled → price 1<<13 (new per-call counter, more work)
        // HF_Aspidochelone disabled → price 1<<4 (legacy single-shot path)
        // C# v3.11.2: this in-handler fee is skipped under HF_Huyao, which
        // prices the call through its `[InteropPrice]` base instead.
        if !self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let price: i64 = if aspid_enabled { 1 << 13 } else { 1 << 4 };
            self.add_cpu_fee(price).map_err(|e| e.to_string())?;
        }
        let bigint = BigInt::from_bytes_le(Sign::Plus, &buffer);
        vm_push(engine, StackItem::from_int(bigint))
    }
    /// Gets the remaining GAS available for execution (matches C# GasLeft).
    pub fn runtime_gas_left(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_gas_left_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_gas_left_with_vm(&mut self, engine: &mut ExecutionEngine) -> Result<(), String> {
        let gas_left = self.gas_left();
        if Self::should_trace_block(self.current_block_index()) {
            eprintln!(
                "TRACE gas_left block={} value={gas_left} consumed_pico={} limit_pico={}",
                self.current_block_index(),
                self.fee_consumed,
                self.fee_amount,
            );
        }
        vm_push_integer(engine, gas_left)
    }
    /// Logs a message
    pub fn runtime_log(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_log_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_log_with_vm(&mut self, engine: &mut ExecutionEngine) -> Result<(), String> {
        let message_bytes = vm_pop_bytes(engine)?;
        if message_bytes.len() > MAX_NOTIFICATION_SIZE {
            return Err(format!(
                "Notification size {} exceeds maximum allowed size of {MAX_NOTIFICATION_SIZE} bytes",
                message_bytes.len()
            ));
        }
        let message = StdString::from_utf8(message_bytes).map_err(|_| {
            "Failed to convert byte array to string: Invalid UTF-8 sequence".to_string()
        })?;
        let container = self.script_container().cloned();
        let script_hash = self.current_script_hash().unwrap_or_else(UInt160::zero);
        let event = LogEventArgs::new_with_optional_container(container, script_hash, message);
        self.emit_log_event(event);
        Ok(())
    }
    /// Sends a notification
    pub fn runtime_notify(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_notify_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_notify_with_vm(&mut self, engine: &mut ExecutionEngine) -> Result<(), String> {
        // Match C# interop argument binding order:
        // System.Runtime.Notify(eventName, state)
        // OnSysCall pops arguments from stack in declaration order, so event name
        // is popped first, then state.
        let event_name = vm_pop_bytes(engine)?;
        let (state, is_struct, root_id) = vm_pop_array_with_kind_and_id(engine)?;
        if event_name.len() > MAX_EVENT_NAME {
            return Err(format!(
                "Event name size {} exceeds maximum allowed size of {MAX_EVENT_NAME} bytes",
                event_name.len()
            ));
        }
        if !self.is_hardfork_enabled(Hardfork::HfBasilisk) {
            return self.runtime_notify_legacy(event_name, state, is_struct, Some(root_id));
        }
        self.runtime_notify_basilisk(event_name, state, is_struct, Some(root_id))
    }
    fn runtime_notify_legacy(
        &mut self,
        event_name_bytes: Vec<u8>,
        state: Vec<StackItem>,
        is_struct: bool,
        root_identity: Option<(usize, neo_vm::StackItemType)>,
    ) -> Result<(), String> {
        // Match C# `ApplicationEngine.RuntimeNotifyV1` check order:
        // contract presence -> BinarySerializer.Serialize -> ToStrictUtf8String.
        {
            let state_arc = self.current_execution_state().map_err(|e| e.to_string())?;
            let state_guard = state_arc.lock();
            if state_guard.contract.is_none() {
                return Err("Notifications are not allowed in dynamic scripts.".to_string());
            }
        }
        self.ensure_notification_size_with_root(&state, root_identity)?;
        let event_name = StdString::from_utf8(event_name_bytes)
            .map_err(|_| "Failed to convert event name to UTF-8 string".to_string())?;
        let script_hash = self.current_script_hash().unwrap_or_else(UInt160::zero);
        self.send_notification_counted_with_kind(script_hash, event_name, state, is_struct)
            .map(|_| ())
    }
    fn runtime_notify_basilisk(
        &mut self,
        event_name_bytes: Vec<u8>,
        state: Vec<StackItem>,
        is_struct: bool,
        root_identity: Option<(usize, neo_vm::StackItemType)>,
    ) -> Result<(), String> {
        let event_name = StdString::from_utf8(event_name_bytes)
            .map_err(|_| "Failed to convert event name to UTF-8 string".to_string())?;
        let script_hash = self.current_script_hash().unwrap_or_else(UInt160::zero);
        let (contract, event_idx) = {
            let state_arc = self.current_execution_state().map_err(|e| e.to_string())?;
            let guard = state_arc.lock();
            let contract = guard
                .contract
                .clone()
                .ok_or_else(|| "Notifications are not allowed in dynamic scripts.".to_string())?;
            drop(guard);
            let event_idx = contract
                .manifest
                .abi
                .events
                .iter()
                .position(|descriptor| descriptor.name == event_name)
                .ok_or_else(|| format!("Event `{event_name}` does not exist."))?;
            (contract, event_idx)
        };
        let parameters = &contract.manifest.abi.events[event_idx].parameters;
        if parameters.len() != state.len() {
            return Err(
                "The number of the arguments does not match the formal parameters of the event."
                    .to_string(),
            );
        }
        validate_event_parameters(&state, parameters)?;
        self.ensure_notification_size_with_root(&state, root_identity)?;
        let count =
            self.send_notification_counted_with_kind(script_hash, event_name, state, is_struct)?;
        // C# v3.11.2: Huyao prices every item visited while copying the
        // arguments, on top of the syscall's `[InteropPrice]` base.
        if self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let femto = op_code_prices_v1::NOTIFY_PRICE_PER_ITEM
                .checked_mul(count)
                .and_then(|value| value.checked_mul(self.exec_fee_factor))
                .ok_or_else(|| "Notify fee overflow".to_string())?;
            self.add_femto_gas(femto, true).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    /// Gets notifications
    pub fn runtime_get_notifications(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_get_notifications_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_get_notifications_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<(), String> {
        let hash = if vm_peek_is_null(engine, 0)? {
            vm_pop(engine)?;
            None
        } else {
            let bytes = vm_pop_bytes(engine)?;
            if bytes.len() != 20 {
                return Err("Invalid hash length".to_string());
            }
            Some(UInt160::from_bytes(&bytes).map_err(|e| e.to_string())?)
        };
        // C# `ApplicationEngine.Runtime.cs:541-550`: check MaxStackSize and charge the
        // HF_Huyao per-notification fee before allocating/deep-copying `notifyArray`.
        let matching_count = self.count_matching_notifications(hash);
        if matching_count > engine.limits().max_stack_size as usize {
            return Err("Too many notifications".to_string());
        }
        if self.is_hardfork_enabled(Hardfork::HfHuyao) && matching_count > 0 {
            let femto = op_code_prices_v1::GET_NOTIFICATIONS_PRICE_PER_NOTIFICATION
                .checked_mul(matching_count as i64)
                .and_then(|value| value.checked_mul(self.exec_fee_factor))
                .ok_or_else(|| "GetNotifications fee overflow".to_string())?;
            self.add_femto_gas(femto, true).map_err(|e| e.to_string())?;
        }
        let notifications = self.build_notifications_array(hash, matching_count)?;
        vm_push_array(engine, notifications)
    }
    /// Burns gas
    pub fn runtime_burn_gas(&mut self, amount: i64) -> Result<(), String> {
        if amount <= 0 {
            return Err("GAS must be positive.".to_string());
        }
        let datoshi = u64::try_from(amount).map_err(|_| "GAS amount overflow".to_string())?;
        self.charge_execution_fee(datoshi)
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Gets the signers of the current transaction (matches C# GetCurrentSigners).
    pub fn runtime_current_signers(&mut self) -> Result<(), String> {
        let mut vm = self.vm_engine.take();
        let result = self.runtime_current_signers_with_vm(&mut vm);
        self.vm_engine.restore(vm);
        result
    }
    fn runtime_current_signers_with_vm(
        &mut self,
        engine: &mut ExecutionEngine,
    ) -> Result<(), String> {
        // C# v3.11.2 `RuntimeCurrentSigners`: the reference count is captured
        // before conversion and push, and Huyao prices every reference created
        // (including the single Null pushed when there is no Transaction container).
        let refs_before = engine.reference_counter().signed_count() as i64;
        let tx_signers = self.get_script_container().and_then(|container| {
            container
                .as_ref()
                .as_any()
                .downcast_ref::<Transaction>()
                .map(|tx| tx.signers().to_vec())
        });
        match tx_signers {
            Some(signers) => {
                let items = signers
                    .iter()
                    .map(|s| signer_to_stack_item(s).map_err(|e| e.to_string()))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                vm_push_array(engine, items)?;
            }
            None => {
                vm_push_null(engine)?;
            }
        }
        if self.is_hardfork_enabled(Hardfork::HfHuyao) {
            let refs_delta = engine.reference_counter().signed_count() as i64 - refs_before;
            if refs_delta > 0 {
                let femto = op_code_prices_v1::CURRENT_SIGNERS_PRICE_PER_REF
                    .checked_mul(refs_delta)
                    .and_then(|value| value.checked_mul(self.exec_fee_factor))
                    .ok_or_else(|| "CurrentSigners fee overflow".to_string())?;
                self.add_femto_gas(femto, true).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}
fn runtime_platform_handler(
    _app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.Platform",
        vm_push_string(engine, "NEO".to_string()),
    )
}
fn runtime_get_trigger_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetTrigger",
        vm_push_integer(engine, i64::from(app.trigger_type().bits())),
    )
}
fn runtime_get_network_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetNetwork",
        vm_push_integer(engine, app.protocol_settings().network as i64),
    )
}
fn runtime_get_address_version_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetAddressVersion",
        vm_push_integer(engine, app.protocol_settings().address_version as i64),
    )
}
fn runtime_get_time_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = app
        .get_current_block_time()
        .and_then(|time| vm_push(engine, StackItem::from_int(BigInt::from(time))));
    interop_service_result("System.Runtime.GetTime", result)
}
fn runtime_get_script_container_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = (|| {
        let container = app
            .get_script_container()
            .cloned()
            .ok_or_else(|| "No script container".to_string())?;
        if let Some(transaction) = container.as_any().downcast_ref::<Transaction>() {
            vm_push(
                engine,
                transaction_to_stack_item(transaction).map_err(|e| e.to_string())?,
            )
        } else {
            Err("Script container does not implement Interoperable".to_string())
        }
    })();
    interop_service_result("System.Runtime.GetScriptContainer", result)
}
fn runtime_load_script_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let result = (|| {
        let script = vm_pop_bytes(engine)?;
        let call_flags_value = vm_pop_integer(engine)?;
        let args = vm_pop_array(engine)?;
        if call_flags_value < 0 || call_flags_value > u8::MAX as i64 {
            return Err("Invalid call flags value".to_string());
        }
        let raw = call_flags_value as u8;
        let Some(call_flags) = CallFlags::from_bits(raw) else {
            return Err(format!("Invalid call flags: {call_flags_value}"));
        };
        app.runtime_load_script_with_vm(engine, script, call_flags, args)
    })();
    interop_service_result("System.Runtime.LoadScript", result)
}
fn runtime_get_executing_script_hash_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetExecutingScriptHash",
        app.runtime_get_executing_script_hash_with_vm(engine),
    )
}
fn runtime_get_calling_script_hash_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetCallingScriptHash",
        app.runtime_get_calling_script_hash_with_vm(engine),
    )
}
fn runtime_get_entry_script_hash_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetEntryScriptHash",
        app.runtime_get_entry_script_hash_with_vm(engine),
    )
}
fn runtime_check_witness_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.CheckWitness",
        app.runtime_check_witness_with_vm(engine),
    )
}
fn runtime_get_invocation_counter_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetInvocationCounter",
        app.runtime_get_invocation_counter_with_vm(engine),
    )
}
fn runtime_get_random_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetRandom",
        app.runtime_get_random_with_vm(engine),
    )
}
fn runtime_gas_left_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GasLeft",
        app.runtime_gas_left_with_vm(engine),
    )
}
fn runtime_log_handler(app: &mut ApplicationEngine, engine: &mut ExecutionEngine) -> VmResult<()> {
    interop_service_result("System.Runtime.Log", app.runtime_log_with_vm(engine))
}
fn runtime_notify_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    match app.runtime_notify_with_vm(engine) {
        Ok(()) => Ok(()),
        Err(error) if error == "Specified method is not supported." => Err(VmError::NotSupported),
        Err(error) => Err(interop_service_error("System.Runtime.Notify", error)),
    }
}
fn runtime_get_notifications_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.GetNotifications",
        app.runtime_get_notifications_with_vm(engine),
    )
}
fn runtime_burn_gas_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    let amount_item = engine.pop()?;
    let amount = amount_item.into_int()?.to_i64().ok_or_else(|| {
        interop_service_error(
            "System.Runtime.BurnGas",
            "Gas amount does not fit into i64".to_string(),
        )
    })?;
    interop_service_result("System.Runtime.BurnGas", app.runtime_burn_gas(amount))
}
fn runtime_current_signers_handler(
    app: &mut ApplicationEngine,
    engine: &mut ExecutionEngine,
) -> VmResult<()> {
    interop_service_result(
        "System.Runtime.CurrentSigners",
        app.runtime_current_signers_with_vm(engine),
    )
}
pub(crate) fn register_runtime_interops(
    engine: &mut dyn super::state::InteropRegistration,
) -> VmResult<()> {
    engine.register_host_service_huyao(
        "System.Runtime.Platform",
        1 << 3,
        op_code_prices_v1::GET_PLATFORM_PRICE,
        CallFlags::NONE,
        runtime_platform_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetTrigger",
        1 << 3,
        op_code_prices_v1::GET_TRIGGER_PRICE,
        CallFlags::NONE,
        runtime_get_trigger_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetNetwork",
        1 << 3,
        op_code_prices_v1::GET_NETWORK_PRICE,
        CallFlags::NONE,
        runtime_get_network_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetAddressVersion",
        1 << 3,
        op_code_prices_v1::GET_PLATFORM_PRICE,
        CallFlags::NONE,
        runtime_get_address_version_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetTime",
        1 << 3,
        op_code_prices_v1::GET_TIME_PRICE,
        CallFlags::NONE,
        runtime_get_time_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetScriptContainer",
        1 << 3,
        op_code_prices_v1::GET_SCRIPT_CONTAINER_PRICE,
        CallFlags::NONE,
        runtime_get_script_container_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.LoadScript",
        1 << 15,
        op_code_prices_v1::LOAD_SCRIPT_BASE_PRICE,
        CallFlags::ALLOW_CALL,
        runtime_load_script_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetExecutingScriptHash",
        1 << 4,
        op_code_prices_v1::CURRENT_SCRIPT_HASH_PRICE,
        CallFlags::NONE,
        runtime_get_executing_script_hash_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetCallingScriptHash",
        1 << 4,
        op_code_prices_v1::CALLING_SCRIPT_HASH_PRICE,
        CallFlags::NONE,
        runtime_get_calling_script_hash_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetEntryScriptHash",
        1 << 4,
        op_code_prices_v1::ENTRY_SCRIPT_HASH_PRICE,
        CallFlags::NONE,
        runtime_get_entry_script_hash_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.CheckWitness",
        1 << 10,
        op_code_prices_v1::CHECK_WITNESS_BASE_PRICE,
        CallFlags::NONE,
        runtime_check_witness_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetInvocationCounter",
        1 << 4,
        op_code_prices_v1::GET_INVOCATION_COUNTER_PRICE,
        CallFlags::NONE,
        runtime_get_invocation_counter_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetRandom",
        0,
        op_code_prices_v1::GET_RANDOM_PRICE,
        CallFlags::NONE,
        runtime_get_random_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GasLeft",
        1 << 4,
        op_code_prices_v1::GAS_LEFT_PRICE,
        CallFlags::NONE,
        runtime_gas_left_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.Log",
        1 << 15,
        op_code_prices_v1::RUNTIME_LOG_PRICE,
        CallFlags::ALLOW_NOTIFY,
        runtime_log_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.Notify",
        1 << 15,
        op_code_prices_v1::NOTIFY_BASE_PRICE,
        CallFlags::ALLOW_NOTIFY,
        runtime_notify_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.GetNotifications",
        1 << 12,
        op_code_prices_v1::GET_NOTIFICATIONS_BASE_PRICE,
        CallFlags::NONE,
        runtime_get_notifications_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.BurnGas",
        1 << 4,
        op_code_prices_v1::BURN_GAS_PRICE,
        CallFlags::NONE,
        runtime_burn_gas_handler,
    )?;
    engine.register_host_service_huyao(
        "System.Runtime.CurrentSigners",
        1 << 4,
        op_code_prices_v1::CURRENT_SIGNERS_BASE_PRICE,
        CallFlags::NONE,
        runtime_current_signers_handler,
    )?;
    Ok(())
}
fn validate_event_parameters(
    state: &[StackItem],
    parameters: &[ContractParameterDefinition],
) -> Result<(), String> {
    for (item, parameter) in state.iter().zip(parameters.iter()) {
        if !matches_parameter_type(item, parameter.param_type) {
            return Err(format!(
                "The type of the argument `{}` does not match the formal parameter.",
                parameter.name
            ));
        }
    }
    Ok(())
}
fn matches_parameter_type(item: &StackItem, expected: ContractParameterType) -> bool {
    use ContractParameterType::*;
    let item_type = item.stack_item_type();
    if matches!(item_type, StackItemType::Pointer) {
        return false;
    }
    match expected {
        Any => true,
        Boolean => matches!(item_type, StackItemType::Boolean),
        Integer => matches!(item_type, StackItemType::Integer),
        ByteArray => {
            matches!(item_type, StackItemType::Any)
                || matches!(item_type, StackItemType::ByteString | StackItemType::Buffer)
        }
        String => {
            if matches!(item_type, StackItemType::ByteString | StackItemType::Buffer) {
                match item.as_bytes() {
                    Ok(bytes) => StdString::from_utf8(bytes).is_ok(),
                    Err(_) => false,
                }
            } else {
                false
            }
        }
        Hash160 => match item_type {
            StackItemType::Any => true,
            StackItemType::ByteString | StackItemType::Buffer => item
                .as_bytes()
                .is_ok_and(|bytes| bytes.len() == ADDRESS_SIZE),
            _ => false,
        },
        Hash256 => match item_type {
            StackItemType::Any => true,
            StackItemType::ByteString | StackItemType::Buffer => {
                item.as_bytes().is_ok_and(|bytes| bytes.len() == HASH_SIZE)
            }
            _ => false,
        },
        PublicKey => match item_type {
            StackItemType::Any => true,
            StackItemType::ByteString | StackItemType::Buffer => {
                item.as_bytes().is_ok_and(|bytes| bytes.len() == 33)
            }
            _ => false,
        },
        Signature => match item_type {
            StackItemType::Any => true,
            StackItemType::ByteString | StackItemType::Buffer => {
                item.as_bytes().is_ok_and(|bytes| bytes.len() == 64)
            }
            _ => false,
        },
        Array => matches!(
            item_type,
            StackItemType::Any | StackItemType::Array | StackItemType::Struct
        ),
        Map => matches!(item_type, StackItemType::Any | StackItemType::Map),
        InteropInterface => matches!(
            item_type,
            StackItemType::Any | StackItemType::InteropInterface
        ),
        _ => false,
    }
}
