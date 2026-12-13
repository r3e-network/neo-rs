use super::RpcServer;
use crate::rpc_exception::RpcException;
use crate::rpc_method_attribute::RpcMethodDescriptor;
use serde_json::Value;
use std::sync::Arc;

/// Handler callback type for registered JSON-RPC methods.
pub type RpcCallback =
    dyn Fn(&RpcServer, &[Value]) -> Result<Value, RpcException> + Send + Sync + 'static;

/// A single registered JSON-RPC method: its descriptor plus the callback that
/// serves it.
pub struct RpcHandler {
    descriptor: RpcMethodDescriptor,
    callback: Arc<RpcCallback>,
}

impl std::fmt::Debug for RpcHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcHandler")
            .field("descriptor", &self.descriptor)
            .finish_non_exhaustive()
    }
}

impl RpcHandler {
    /// Binds a method descriptor to the callback that implements it.
    pub fn new(descriptor: RpcMethodDescriptor, callback: Arc<RpcCallback>) -> Self {
        Self {
            descriptor,
            callback,
        }
    }

    /// Returns the method metadata descriptor.
    #[must_use]
    pub const fn descriptor(&self) -> &RpcMethodDescriptor {
        &self.descriptor
    }

    /// Returns a shared reference to the handler callback.
    #[must_use]
    pub fn callback(&self) -> Arc<RpcCallback> {
        Arc::clone(&self.callback)
    }

    /// Finds the handler registered for `method`, matching ASCII
    /// case-insensitively.
    #[must_use]
    pub fn find<'a>(handlers: &'a [RpcHandler], method: &str) -> Option<&'a RpcHandler> {
        handlers
            .iter()
            .find(|handler| handler.descriptor().name.eq_ignore_ascii_case(method))
    }
}

pub(crate) fn rpc_handler(
    name: &'static str,
    func: fn(&RpcServer, &[Value]) -> Result<Value, RpcException>,
) -> RpcHandler {
    RpcHandler::new(RpcMethodDescriptor::new(name), Arc::new(func))
}

pub(crate) fn protected_rpc_handler(
    name: &'static str,
    func: fn(&RpcServer, &[Value]) -> Result<Value, RpcException>,
) -> RpcHandler {
    RpcHandler::new(RpcMethodDescriptor::new_protected(name), Arc::new(func))
}
