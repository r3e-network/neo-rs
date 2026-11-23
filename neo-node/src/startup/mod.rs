//! Startup orchestration for neo-node.
//!
//! This module contains the node startup sequence: configuration loading,
//! storage selection, service initialization, signal handling, and graceful
//! shutdown.

pub(crate) mod cli;
mod config;
mod logging;
mod reference_roots;
mod run;
pub(crate) mod services;
mod signal;
mod tasks;

// The admin console (outside this module) needs the task registry and the
// profile validator; re-export them instead of widening the modules.
#[cfg(feature = "admin")]
pub(crate) use config::validate_node_config;
#[cfg(feature = "admin")]
pub(crate) use tasks::BackgroundTasks;

pub(crate) use run::run;
