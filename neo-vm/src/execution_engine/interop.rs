//
// interop.rs - Interop service methods
//

use super::{ExecutionEngine, InteropHost, InteropService, VmError, VmResult};

impl ExecutionEngine {
    /// Sets the interop service used for syscall dispatch.
    pub fn set_interop_service(&mut self, service: InteropService) {
        self.interop_service = Some(service);
    }

    /// Clears the currently assigned interop service.
    pub fn clear_interop_service(&mut self) {
        self.interop_service = None;
    }

    /// Returns a reference to the configured interop service, if any.
    #[must_use]
    pub const fn interop_service(&self) -> Option<&InteropService> {
        self.interop_service.as_ref()
    }

    /// Returns a mutable reference to the configured interop service, if any.
    pub fn interop_service_mut(&mut self) -> Option<&mut InteropService> {
        self.interop_service.as_mut()
    }

    /// Invokes a syscall using the supplied scoped interop host.
    pub fn invoke_host_syscall_with_host<'h>(
        &mut self,
        hash: u32,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> Option<VmResult<()>> {
        host.map(|h| h.invoke_syscall(self, hash))
    }

    /// Invokes the CALLT opcode by delegating to the supplied scoped interop host.
    pub fn invoke_callt_with_host<'h>(
        &mut self,
        token_id: u16,
        host: Option<&mut (dyn InteropHost + 'h)>,
    ) -> VmResult<()> {
        if let Some(h) = host {
            h.on_callt(self, token_id)
        } else {
            Err(VmError::invalid_operation_msg(format!(
                "CALLT (token {token_id}) requires ApplicationEngine context. \
                 No interop host configured."
            )))
        }
    }

    /// Invokes the CALLT opcode without an active interop host (always returns an error).
    pub fn invoke_callt(&mut self, token_id: u16) -> VmResult<()> {
        self.invoke_callt_with_host(token_id, None)
    }
}
