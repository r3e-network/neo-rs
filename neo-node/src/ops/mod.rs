//! Node operations, observability, health probes, telemetry, and diagnostic subcommands.

#[cfg(all(feature = "mcp", feature = "admin"))]
pub(crate) mod agent;
pub(crate) mod crash_recovery;
pub(crate) mod devnet;
pub(crate) mod doctor;
pub(crate) mod explorer;
pub(crate) mod flight_recorder;
pub(crate) mod hardfork_sentinel;
pub(crate) mod health;
pub(crate) mod init_config;
pub(crate) mod input_format;
#[cfg(feature = "admin")]
pub(crate) mod integrations;
pub(crate) mod listeners;
pub(crate) mod logging;
pub(crate) mod memory_guard;
pub(crate) mod metrics;
pub(crate) mod neofs_node;
pub(crate) mod role;
pub(crate) mod schema_version;
pub(crate) mod service;
pub(crate) mod shadow_canary;
pub(crate) mod storage_dumper;
#[cfg(any(feature = "admin", feature = "full", feature = "mdbx"))]
pub(crate) mod store_stat;
pub(crate) mod supervisor;
pub(crate) mod tui;
pub(crate) mod upgrade;
