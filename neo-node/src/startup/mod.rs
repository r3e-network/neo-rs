//! Startup orchestration for neo-node.
//!
//! This module contains the node startup sequence: configuration loading,
//! storage selection, service initialization, signal handling, and graceful
//! shutdown.

pub(crate) mod anchor_store;
pub(crate) mod ban_list_store;
pub(crate) mod cli;
mod config;
mod health_metrics;
pub(crate) mod mempool_store;
pub(crate) mod rebroadcast;
mod reference_roots;
mod run;
pub(crate) mod services;
mod signal;
pub(crate) mod tasks;
pub(crate) mod writers;
pub(crate) use writers::LOCK_NAME as STORE_WRITER_LOCK;

// The admin console (outside this module) needs the task registry and the
// profile validator, and the profile tests exercise the validator; re-export
// them instead of widening the modules. The AI diagnostics host takes the task
// registry as well, so that re-export is not tied to the admin feature.
#[cfg(test)]
pub(crate) use config::validate_node_config;
#[cfg(any(feature = "admin", test))]
pub(crate) use config::validate_node_config_with_wallet;
#[cfg(all(test, feature = "admin", feature = "mcp"))]
pub(crate) use health_metrics::spawn_metrics_pump;
#[cfg(feature = "admin")]
pub(crate) use run::cli_supplies_wallet;
pub(crate) use run::log_acc_import_summary;
#[cfg(unix)]
pub(crate) use signal::notify_systemd_to;
pub(crate) use signal::parse_watchdog_interval;
pub(crate) use signal::stop_requested;
pub(crate) use tasks::BackgroundTasks;

// The storage backup (outside this module) carries the storage marker files
// into a backup; its drill boots a node the way this module does.
pub(crate) use config::{NETWORK_METADATA_FILE, VERSION_METADATA_FILE};
#[cfg(all(test, feature = "full"))]
pub(crate) use config::{check_storage_network, select_store_provider};

pub(crate) use run::{StartupOutcome, run, stage_ncsp, validate_chain_state};
