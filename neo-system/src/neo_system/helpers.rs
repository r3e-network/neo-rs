//! Internal helper functions for the neo_system module.
//!
//! This module provides utility functions used internally by the NeoSystem:
//!
//! - `initialise_plugins` - Bootstrap event logging (plugin system removed)
//! - `hydration_error` - Convert ledger hydration failures to CoreError

use std::sync::Arc;

use tracing::{debug, info};

use neo_execution::error::{CoreError, CoreResult};

use super::NeoSystem;

/// Initializes node startup lifecycle logging.
pub(crate) fn initialise_plugins(_system: &Arc<NeoSystem>) -> CoreResult<()> {
    info!(target: "neo", "Node starting");
    debug!(target: "neo::events", "node started");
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
