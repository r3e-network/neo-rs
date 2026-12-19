//
// control_flow.rs - Jump, call, and syscall operations
//

use super::{ExecutionEngine, InteropHost, VmError, VmResult};

impl ExecutionEngine {
    /// Executes a jump to the specified absolute position in the current script.
    ///
    /// # Arguments
    /// * `position` - The target instruction pointer position
    ///
    /// # Errors
    /// Returns an error if the position is out of bounds or no context exists.
    #[inline]
    pub fn execute_jump(&mut self, position: i32) -> VmResult<()> {
        let script_len = self
            .current_context()
            .map(|ctx| ctx.script().len())
            .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;

        if position < 0 || (position as usize) >= script_len {
            return Err(VmError::InvalidJump(position));
        }

        let context = self
            .current_context_mut()
            .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;
        context.set_instruction_pointer(position as usize);
        self.is_jumping = true;
        Ok(())
    }

    /// Executes a jump by a relative offset from the current instruction pointer.
    ///
    /// # Arguments
    /// * `offset` - The relative offset to jump by
    ///
    /// # Errors
    /// Returns an error if the resulting position is out of bounds.
    #[inline]
    pub fn execute_jump_offset(&mut self, offset: i32) -> VmResult<()> {
        let current_ip = self
            .current_context()
            .map(super::super::execution_context::ExecutionContext::instruction_pointer)
            .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;

        let new_position = (current_ip as i64)
            .checked_add(i64::from(offset))
            .ok_or_else(|| VmError::InvalidJump(offset))?;

        if new_position < 0 || new_position > i64::from(i32::MAX) {
            return Err(VmError::InvalidJump(offset));
        }

        self.execute_jump(new_position as i32)
    }

    /// Executes a call to the specified position, creating a new execution context.
    ///
    /// # Arguments
    /// * `position` - The target position in the current script
    ///
    /// # Errors
    /// Returns an error if the position is out of bounds or no context exists.
    pub fn execute_call(&mut self, position: usize) -> VmResult<()> {
        self.execute_call_with_host(position, None)
    }

    /// Executes a call to `position`, notifying `host` when the callee context loads.
    pub fn execute_call_with_host<'h>(
        &mut self,
        position: usize,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        let context = self
            .current_context()
            .ok_or_else(|| VmError::invalid_operation_msg("No current context"))?;
        if position > context.script().len() {
            return Err(VmError::invalid_operation_msg(format!(
                "Call target out of range: {position}"
            )));
        }

        let new_context = context.clone_with_position(position);
        self.load_context_with_host(new_context, host)?;

        Ok(())
    }

    /// Handles system calls. Delegates to the configured interop service when available.
    ///
    /// The service stays installed for the whole call. `System.Contract.Call`
    /// runs the callee before it returns, and that callee issues its own
    /// syscalls. Removing the service for the outer call made the inner
    /// `System.Storage.GetContext` fail with "not supported" and aborted the
    /// MainNet Proxy deploy at block 10550.
    ///
    /// The engine holds no Neo syscall table of its own: names, prices and
    /// required call flags all come from the descriptors the host registered
    /// on the interop service, so `ApplicationEngine` stays the single owner of
    /// host-service metadata.
    pub fn on_syscall(&mut self, descriptor: u32) -> VmResult<()> {
        self.on_syscall_with_host(descriptor, None)
    }

    /// Handles system calls using an explicit scoped interop host.
    pub fn on_syscall_with_host<'h>(
        &mut self,
        descriptor: u32,
        mut host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        let Some(service) = self.interop_service.as_ref() else {
            return Err(VmError::invalid_operation_msg(format!(
                "Syscall {descriptor} not supported"
            )));
        };

        if !service.has_vm_callbacks()
            && let Some(h) = host.as_deref_mut()
            && let Some(result) = h.try_invoke_fast_syscall(self, descriptor)
        {
            return result;
        }

        let prepared = self
            .interop_service
            .as_ref()
            .and_then(|service| service.dynamic_dispatch(descriptor));
        let Some(prepared) = prepared else {
            return Err(VmError::invalid_operation_msg(format!(
                "Syscall 0x{descriptor:08x} not registered"
            )));
        };

        // Host-owned services carry no VM callback: the host registered this
        // descriptor together with its price and call flags, and the host
        // enforces both. Re-checking them here would recreate the duplicated
        // policy this design removes.
        if prepared.host_owned {
            return match self.invoke_host_syscall_with_host(descriptor, host) {
                Some(result) => result,
                None => {
                    let name = self
                        .interop_service
                        .as_ref()
                        .and_then(|service| service.syscall_name(descriptor))
                        .unwrap_or("<unregistered>");
                    Err(VmError::invalid_operation_msg(format!(
                        "Syscall {name} requires an interop host"
                    )))
                }
            };
        }

        if !self.has_call_flags(prepared.required_call_flags) {
            return Err(VmError::invalid_operation_msg(format!(
                "Missing required call flags: {:?}",
                prepared.required_call_flags
            )));
        }
        if let Some(callback) = prepared.handler {
            return callback(self);
        }
        Err(VmError::invalid_operation_msg(format!(
            "Syscall 0x{descriptor:08x} has no handler"
        )))
    }
}
