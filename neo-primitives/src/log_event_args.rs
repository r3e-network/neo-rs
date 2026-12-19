//! LogEventArgs - matches C# Neo.SmartContract.LogEventArgs exactly

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::*;
use crate::{UInt160, Verifiable};
#[cfg(not(feature = "std"))]
use alloc::sync::Arc;
use core::fmt;
#[cfg(feature = "std")]
use std::sync::Arc;

/// The EventArgs of ApplicationEngine.Log (matches C# LogEventArgs)
#[derive(Clone)]
pub struct LogEventArgs {
    /// The container that containing the executed script
    pub script_container: Option<Arc<dyn Verifiable>>,

    /// The script hash of the contract that sends the log
    pub script_hash: UInt160,

    /// The message of the log
    pub message: String,
}

impl LogEventArgs {
    /// Initializes a new instance
    pub fn new(container: Arc<dyn Verifiable>, script_hash: UInt160, message: String) -> Self {
        Self::new_with_optional_container(Some(container), script_hash, message)
    }

    /// Initializes a new instance when `script_container` may be `None` (containerless execution).
    pub fn new_with_optional_container(
        container: Option<Arc<dyn Verifiable>>,
        script_hash: UInt160,
        message: String,
    ) -> Self {
        Self {
            script_container: container,
            script_hash,
            message,
        }
    }
}

impl fmt::Debug for LogEventArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogEventArgs")
            .field("script_hash", &self.script_hash)
            .field("message", &self.message)
            .finish()
    }
}
