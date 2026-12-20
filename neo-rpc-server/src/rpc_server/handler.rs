use super::RpcServer;
use crate::rpc_error::RpcError;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

/// Descriptor for registered JSON-RPC methods with authentication metadata.
#[derive(Debug, Clone, Deserialize)]
pub struct RpcMethodDescriptor {
    /// The name of the RPC method.
    pub name: String,
    /// Whether this method requires authenticated RPC credentials.
    #[serde(default)]
    pub requires_auth: bool,
}

impl RpcMethodDescriptor {
    /// Creates a new RPC method descriptor.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            requires_auth: false,
        }
    }

    /// Creates a new RPC method descriptor marked as protected.
    pub fn new_protected(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            requires_auth: true,
        }
    }

    /// Returns whether this method requires authentication.
    #[must_use]
    pub const fn requires_auth(&self) -> bool {
        self.requires_auth
    }
}

/// Handler callback type for registered JSON-RPC methods.
pub type RpcCallback =
    dyn Fn(&RpcServer, &[Value]) -> Result<Value, RpcError> + Send + Sync + 'static;

/// Zero-DOM handler callback returning pre-serialized JSON result bytes.
pub type RpcRawCallback =
    dyn Fn(&RpcServer, &[Value]) -> Result<Vec<u8>, RpcError> + Send + Sync + 'static;

/// A single registered JSON-RPC method: its descriptor plus the callback that
/// serves it.
pub struct RpcHandler {
    descriptor: RpcMethodDescriptor,
    callback: Arc<RpcCallback>,
    raw_callback: Option<Arc<RpcRawCallback>>,
    inline_safe: bool,
}

impl std::fmt::Debug for RpcHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcHandler")
            .field("descriptor", &self.descriptor)
            .field("inline_safe", &self.inline_safe)
            .finish_non_exhaustive()
    }
}

impl RpcHandler {
    /// Binds a method descriptor to the callback that implements it.
    pub fn new(descriptor: RpcMethodDescriptor, callback: Arc<RpcCallback>) -> Self {
        Self {
            descriptor,
            callback,
            raw_callback: None,
            inline_safe: false,
        }
    }

    /// Attaches an optional zero-DOM serializer returning JSON result bytes directly.
    #[must_use]
    pub fn with_raw_callback(mut self, raw_callback: Arc<RpcRawCallback>) -> Self {
        self.raw_callback = Some(raw_callback);
        self
    }

    /// Marks this handler as safe to run inline on a Tokio async worker thread
    /// (non-blocking, VM-free, and never calls `block_on_rpc` / `block_on_send`).
    #[must_use]
    pub const fn with_inline_safe(mut self) -> Self {
        self.inline_safe = true;
        self
    }

    /// Returns whether this handler may execute inline without `spawn_blocking`.
    #[must_use]
    pub const fn is_inline_safe(&self) -> bool {
        self.inline_safe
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

    /// Returns the optional zero-DOM raw JSON callback, if attached.
    #[must_use]
    pub fn raw_callback(&self) -> Option<Arc<RpcRawCallback>> {
        self.raw_callback.as_ref().map(Arc::clone)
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
    func: fn(&RpcServer, &[Value]) -> Result<Value, RpcError>,
) -> RpcHandler {
    RpcHandler::new(RpcMethodDescriptor::new(name), Arc::new(func))
}

pub(crate) fn protected_rpc_handler(
    name: &'static str,
    func: fn(&RpcServer, &[Value]) -> Result<Value, RpcError>,
) -> RpcHandler {
    RpcHandler::new(RpcMethodDescriptor::new_protected(name), Arc::new(func))
}
