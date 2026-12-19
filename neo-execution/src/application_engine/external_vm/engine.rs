use super::*;
impl ApplicationEngine {
    pub(super) fn prepare_external_vm_execution(&self) -> Option<ExternalVmExecution> {
        // The bridge remains an explicit experiment until it supports method slots
        // and beats canonical execution in no-profiler A/B replay. Keep the disable
        // switch as well so one experimental binary can run alternating comparisons.
        if !neo_primitives::process_flag!("NEO_RS_ENABLE_EXTERNAL_VM", false)
            || neo_primitives::process_switch!("NEO_RS_DISABLE_EXTERNAL_VM")
        {
            return None;
        }
        if external_vm_depth_exhausted() {
            return None;
        }
        // Diagnostics must not change consensus semantics by forcing the jump-table path.
        if !self.pending_native_calls.is_empty()
            || !self.pending_native_completions.is_empty()
            || self.use_dynamic_pricing
        {
            return None;
        }
        let engine = self.vm_engine.engine();
        if matches!(engine.state(), VMState::HALT | VMState::FAULT) {
            return None;
        }
        // If any caller frame on the invocation stack has an active TRY block,
        // keep child frames on the canonical engine so catchable exceptions can
        // unwind into the caller's handler rather than terminating via
        // `ExternalVmHost::host_errors_are_fatal() -> true`.
        if engine
            .invocation_stack()
            .iter()
            .any(|ctx| ctx.try_stack_len() > 0)
        {
            return None;
        }
        let context = engine.current_context()?;
        if context.local_variables().is_some()
            || context.arguments().is_some()
            || context.try_stack().is_some()
            || context.has_static_fields()
        {
            return None;
        }
        let script = context.script().as_bytes();
        if script_uses_application_engine_host(script) {
            return None;
        }
        // Reject pointers, aliased/cyclic compound identities, or mutable compounds
        // when the frame performs host calls that could observe or mutate aliases.
        if super::stack_item_incompatible_with_external_vm(
            context.evaluation_stack().iter().as_slice(),
            super::script_has_external_host_call(script),
        ) {
            return None;
        }
        // The interpreter refuses values nested deeper than its limit, and the
        // bridge's own walk would never end on a value that contains itself.
        // Such a context remains on the canonical engine.
        if context
            .evaluation_stack()
            .iter()
            .any(|item| canonical_nesting_exceeds(item, neo_vm::MAX_COMPOUND_NESTING_DEPTH))
        {
            return None;
        }
        // Host-only objects cannot be manufactured without their runtime
        // identity. Such a context remains on the canonical engine; objects
        // returned later by syscalls use the bridge's handle table instead.
        let initial_stack = context
            .evaluation_stack()
            .iter()
            .cloned()
            .map(VmStackValue::try_from)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        Some(ExternalVmExecution {
            script: script.to_vec(),
            initial_stack,
            initial_ip: context.instruction_pointer(),
            result_stack_limit: None,
            max_instructions: engine.limits().max_instructions,
            instructions_executed: engine.instructions_executed,
        })
    }
    pub(super) fn apply_external_vm_result(
        &mut self,
        result: neo_vm::ExecutionResult,
        instructions_executed: u64,
    ) -> VMState {
        self.vm_engine.engine_mut().instructions_executed = instructions_executed;
        match result.state {
            VMState::HALT => self.apply_external_vm_halt(instructions_executed),
            VMState::FAULT => {
                let message = external_vm_fault_message(result.fault_message, result.fault_ip);
                self.apply_external_vm_fault(message, instructions_executed)
            }
            other => {
                self.vm_engine.engine_mut().set_state(other);
                other
            }
        }
    }
    fn apply_external_vm_halt(&mut self, instructions_executed: u64) -> VMState {
        // Reuse the canonical RET path after synchronizing the evaluation stack.
        // This preserves rvcount checks, return propagation, dynamic-call null
        // normalization, child snapshot commits, and notification rollback.
        let mut vm = self.vm_engine.take();
        self.sync_cached_vm_state(&vm);
        let result = neo_vm::jump_table::control::ret_with_host(&mut vm, Some(self));
        self.sync_cached_vm_state(&vm);
        let state = vm.state();
        self.vm_engine.restore(vm);
        match result {
            Ok(()) => state,
            Err(error) => self.apply_external_vm_fault(error.to_string(), instructions_executed),
        }
    }
    pub(super) fn apply_external_vm_fault(
        &mut self,
        message: String,
        instructions_executed: u64,
    ) -> VMState {
        // C# `ApplicationEngine.OnFault` clears all accumulated notifications.
        self.notifications.clear();
        if instructions_executed > 0 {
            self.vm_engine.engine_mut().instructions_executed = instructions_executed;
        }
        self.vm_engine
            .engine_mut()
            .set_uncaught_exception(Some(StackItem::from_byte_string(
                message.clone().into_bytes(),
            )));
        self.vm_engine.engine_mut().set_state(VMState::FAULT);
        self.fault_exception = Some(message);
        VMState::FAULT
    }
}
