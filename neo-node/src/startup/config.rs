//! Configuration validation and storage management for neo-node.
//!
//! This module provides production-ready configuration validation, storage
//! access checks, and provider selection logic.

mod storage_checks;
#[cfg(test)]
mod tests;
mod validation;

pub(crate) use storage_checks::{
    NETWORK_METADATA_FILE, VERSION_METADATA_FILE, check_storage_access, check_storage_genesis,
    check_storage_network,
};
#[cfg(test)]
pub(crate) use validation::validate_node_config;
pub(crate) use validation::validate_node_config_with_wallet;
#[cfg(test)]
use validation::{logging_discards_everything, logging_warnings, storage_size_warnings};

use anyhow::Result;
use neo_protocol::ProtocolSettings;
use neo_state_service::StateServiceSettings;
use neo_storage::persistence::StoreProvider;
use neo_storage::persistence::storage::StorageConfig;
use tracing::{info, warn};

#[cfg(feature = "full")]
use neo_storage::persistence::providers::RocksDBStoreProvider;
#[cfg(feature = "full")]
use neo_storage::persistence::providers::rocksdb::BatchCommitConfig;
#[cfg(feature = "mdbx")]
use neo_storage::persistence::providers::{MdbxConfig, MdbxStoreProvider, MdbxSyncProfile};

/// Returns a human-readable build/feature summary string.
pub(crate) fn build_feature_summary() -> String {
    let features = [
        Some("base"),
        #[cfg(feature = "full")]
        Some("full"),
        #[cfg(feature = "mdbx")]
        Some("mdbx"),
        #[cfg(feature = "tee")]
        Some("tee"),
        #[cfg(feature = "hsm")]
        Some("hsm"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();

    format!("features=[{}]", features.join(","))
}

/// Builds state service settings from configuration with full validation.
///
/// This validates all configuration options and ensures consistency with
/// protocol settings and CLI overrides.
pub(crate) fn build_state_service_settings(
    config: &crate::config::NodeConfig,
    storage_path: Option<&str>,
    protocol_settings: &ProtocolSettings,
) -> Result<Option<StateServiceSettings>> {
    let Some(mut settings) = config.state_service_settings(protocol_settings)? else {
        info!("State service not configured");
        return Ok(None);
    };

    // The effective storage path already includes the CLI override.
    if let Some(cli_path) = storage_path {
        settings.path = cli_path.to_string();
    }
    if settings.path.trim().is_empty() {
        anyhow::bail!("State service path cannot be empty");
    }

    if settings.network != protocol_settings.network {
        warn!(
            "State service network ({}) differs from protocol network ({})",
            settings.network, protocol_settings.network
        );
    }

    if settings.max_find_result_items == 0 {
        anyhow::bail!("max_find_result_items must be greater than 0");
    }
    if settings.max_find_result_items > 10000 {
        warn!(
            "max_find_result_items ({}) is very large, may impact performance",
            settings.max_find_result_items
        );
    }

    info!(
        "State service configured: full_state={}, auto_verify={}, max_results={}",
        settings.full_state, settings.auto_verify, settings.max_find_result_items
    );

    Ok(Some(settings))
}

/// Selects the storage provider for the requested backend, failing closed on
/// anything that cannot be honored exactly.
///
/// # Support matrix (verified against neo-storage)
///
/// | Backend   | Availability                    | Behavior |
/// |-----------|---------------------------------|----------|
/// | `memory`  | always                          | Returns `Ok(None)`, the documented delegation signal: `NeoSystem` construction falls back to its built-in default provider, which is the real `MemoryStoreProvider` registered in the `StoreFactory`. A memory store is ephemeral and needs no data path. |
/// | `rocksdb` | requires the `full` feature     | Constructs a real `RocksDBStoreProvider` from the supplied [`StorageConfig`] (including the RocksDB write-batch profile selected via `NEO_ROCKSDB_BATCH_PROFILE`). |
/// | `mdbx` / `hybrid` / `tiered-mdbx` | requires `mdbx` or `full` | Constructs a hybrid tiered [`MdbxStoreProvider`] (`MDBX` hot state + `StaticFileStore` cold segments, sync profile via `NEO_MDBX_SYNC_PROFILE`). |
/// | `leveldb` | never                           | No LevelDB `StoreProvider` implementation exists in neo-storage, so the option fails closed instead of silently degrading to a memory store. |
///
/// Fail-closed policy: an unavailable backend is a hard error. This function
/// never silently substitutes a different backend than the one requested,
/// because a node that asked for persistent storage but quietly received an
/// ephemeral one loses all chain data on restart.
#[cfg(test)]
pub(crate) fn select_store_provider(
    backend: Option<&str>,
    storage_config: StorageConfig,
) -> Result<Option<Box<dyn StoreProvider>>> {
    select_store_provider_with_profile(backend, storage_config, false)
}

pub(crate) fn select_store_provider_with_profile(
    backend: Option<&str>,
    storage_config: StorageConfig,
    prefer_high_throughput: bool,
) -> Result<Option<Box<dyn StoreProvider>>> {
    let backend_name = backend.unwrap_or("memory");
    #[cfg(not(any(feature = "full", feature = "mdbx")))]
    let _ = (&storage_config, prefer_high_throughput);

    match backend_name.to_ascii_lowercase().as_str() {
        "memory" | "" => {
            info!("Selected memory storage backend (ephemeral, no persistence)");
            // `None` is the delegation contract, not a silent skip: NeoSystem
            // construction resolves `None` to the `MemoryStoreProvider` that
            // `StoreFactory` registers by default.
            Ok(None)
        }
        #[cfg(feature = "full")]
        "rocksdb" => {
            let (batch_config, batch_profile) = rocksdb_batch_profile(prefer_high_throughput);
            info!(
                path = %storage_config.path.display(),
                batch_profile,
                "Selected RocksDB storage backend; constructing real provider"
            );
            let provider =
                RocksDBStoreProvider::new(storage_config).with_batch_config(batch_config);
            Ok(Some(Box::new(provider)))
        }
        #[cfg(not(feature = "full"))]
        "rocksdb" => {
            anyhow::bail!(
                "storage backend 'rocksdb' is unavailable: this binary was built without the \
                 'full' feature, so the neo-storage RocksDB provider is not compiled in. \
                 Rebuild with `--features full` or select the 'memory' backend; refusing to \
                 silently fall back to an ephemeral memory store"
            );
        }
        #[cfg(feature = "mdbx")]
        "mdbx" | "hybrid" | "tiered-mdbx" => {
            let (sync_profile, profile_name) = mdbx_sync_profile(prefer_high_throughput);
            info!(
                path = %storage_config.path.display(),
                sync_profile = profile_name,
                "Selected hybrid MDBX + StaticFileStore storage backend; constructing real provider"
            );
            let provider = MdbxStoreProvider::new(
                MdbxConfig::from_storage_config(storage_config).with_sync_profile(sync_profile),
            );
            Ok(Some(Box::new(provider)))
        }
        #[cfg(not(feature = "mdbx"))]
        "mdbx" | "hybrid" | "tiered-mdbx" => {
            anyhow::bail!(
                "storage backend '{backend_name}' is unavailable: this binary was built without the \
                 'mdbx' (or 'full') feature. Rebuild with `--features mdbx` or `--features full` or \
                 select another supported backend; refusing to silently fall back to memory"
            );
        }
        "leveldb" => {
            anyhow::bail!(
                "storage backend 'leveldb' is not supported: neo-storage ships no LevelDB \
                 StoreProvider implementation. Supported backends: memory, rocksdb (full), \
                 mdbx/hybrid (mdbx or full)"
            );
        }
        other => {
            anyhow::bail!(
                "unknown storage backend: '{other}'. Supported backends: memory, rocksdb (full), \
                 mdbx/hybrid (mdbx or full)"
            );
        }
    }
}

#[cfg(feature = "mdbx")]
fn mdbx_sync_profile(prefer_high_throughput: bool) -> (MdbxSyncProfile, &'static str) {
    match std::env::var("NEO_MDBX_SYNC_PROFILE").as_deref() {
        Ok("catch_up" | "catch-up" | "balanced") => (MdbxSyncProfile::CatchUp, "catch_up"),
        Ok("fast_sync" | "fast-sync" | "high_throughput" | "high-throughput") => {
            (MdbxSyncProfile::FastSync, "fast_sync")
        }
        Ok("durable") => (MdbxSyncProfile::Durable, "durable"),
        Err(_) if prefer_high_throughput => (MdbxSyncProfile::FastSync, "fast_sync"),
        Err(_) => (MdbxSyncProfile::Durable, "durable"),
        Ok(other) => {
            warn!(
                value = other,
                "unknown NEO_MDBX_SYNC_PROFILE; falling back to the 'durable' profile"
            );
            (MdbxSyncProfile::Durable, "durable")
        }
    }
}

/// Resolves the RocksDB write-batch commit profile from the
/// `NEO_ROCKSDB_BATCH_PROFILE` environment variable, returning the profile
/// and its human-readable name for logging.
///
/// Recognized values: `balanced`, `durable` (default when unset), and
/// `high_throughput` (also accepted as `high-throughput`, as used by the
/// operations scripts). Unknown values log a warning and fall back to the
/// durable profile rather than guessing at commit semantics.
#[cfg(feature = "full")]
fn rocksdb_batch_profile(prefer_high_throughput: bool) -> (BatchCommitConfig, &'static str) {
    match std::env::var("NEO_ROCKSDB_BATCH_PROFILE").as_deref() {
        Ok("balanced") => (BatchCommitConfig::balanced(), "balanced"),
        Ok("high_throughput" | "high-throughput") => {
            (BatchCommitConfig::high_throughput(), "high_throughput")
        }
        Ok("durable") => (BatchCommitConfig::durable(), "durable"),
        Err(_) if prefer_high_throughput => {
            (BatchCommitConfig::high_throughput(), "high_throughput")
        }
        Err(_) => (BatchCommitConfig::durable(), "durable"),
        Ok(other) => {
            warn!(
                value = other,
                "unknown NEO_ROCKSDB_BATCH_PROFILE; falling back to the 'durable' profile"
            );
            (BatchCommitConfig::durable(), "durable")
        }
    }
}
