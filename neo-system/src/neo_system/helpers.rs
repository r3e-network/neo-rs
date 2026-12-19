//! Internal helper functions for the neo_system module.
//!
//! This module provides utility functions used internally by the NeoSystem:
//!
//! - `initialise_plugins` - Bootstrap event logging (plugin system removed)
//! - `hydration_error` - Convert ledger hydration failures to CoreError

use std::sync::Arc;

use tracing::info;

use crate::events::{PluginEvent, broadcast_plugin_event};
use neo_execution::error::{CoreError, CoreResult};

use super::NeoSystem;

/// Initializes event logging for the node startup.
///
/// This function broadcasts the NodeStarted event. The plugin system
/// has been removed and replaced with simple event logging.
pub(crate) fn initialise_plugins(system: &Arc<NeoSystem>) -> CoreResult<()> {
    info!(target: "neo", "Node starting, broadcasting NodeStarted event");
    broadcast_plugin_event(&PluginEvent::NodeStarted {
        system: Arc::clone(system) as Arc<dyn std::any::Any + Send + Sync>,
    });
    Ok(())
}

/// Converts a channel/task runtime error string into a CoreError.
pub(crate) fn to_core_error(err: impl std::fmt::Display) -> CoreError {
    CoreError::system(err.to_string())
}

/// Converts a ledger hydration failure into a CoreError.
///
/// Hydration rejects persisted state the ledger cannot prove to be a chain, so
/// the lifted error carries the ledger-owned diagnostic verbatim.
pub(crate) fn hydration_error(err: neo_execution::ledger::LedgerHydrationError) -> CoreError {
    CoreError::invalid_operation(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_core_error_preserves_message() {
        let core_err = to_core_error("test_actor not found");
        let msg = format!("{core_err}");
        assert!(msg.contains("test_actor"));
    }
}
