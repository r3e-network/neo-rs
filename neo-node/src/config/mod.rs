//! Neo Node Configuration
//!
//! This module provides configuration parsing for the Neo N3 blockchain node.

pub(crate) mod docker;
mod node_config;
mod plugin_settings;
mod role;
mod sections;
mod storage;
#[cfg(feature = "admin")]
pub(crate) use role::parse_public_key;
pub(crate) use role::{NeoFsNodeSection, NodeRole};
pub(crate) use sections::DbftRemoteSignerSection;

pub(crate) use plugin_settings::{
    legacy_tokens_tracker_store_path, resolve_application_logs_store_path,
    resolve_state_reads_store_path, resolve_tokens_tracker_store_path,
};
pub(crate) use sections::*;
pub(crate) use storage::{StorageBackend, uses_memory};
// Phase 3 S6a: signer-service config sections sank into neo-wallets::signing;
// re-exported here so every historical `crate::config::*` path stays valid.
pub(crate) use neo_keystore::signing::config::*;

#[cfg(test)]
mod tests;
