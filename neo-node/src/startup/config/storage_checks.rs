use anyhow::{Context, Result};
use neo_protocol::ProtocolSettings;
use std::path::Path;
use tracing::{info, warn};

#[cfg(any(feature = "full", feature = "mdbx"))]
use neo_native_contracts::ledger_contract::LedgerContract;
#[cfg(feature = "full")]
use neo_storage::persistence::providers::RocksDBStoreProvider;
#[cfg(feature = "mdbx")]
use neo_storage::persistence::providers::{MdbxConfig, MdbxStoreProvider};
#[cfg(any(feature = "full", feature = "mdbx"))]
use neo_storage::persistence::storage::StorageConfig;
#[cfg(any(feature = "full", feature = "mdbx"))]
use neo_storage::persistence::{Store, StoreCache, StoreProvider};

/// Storage version identifier used for compatibility checking.
///
/// When storage format changes, this version is incremented to prevent
/// incompatible data from being loaded.
const STORAGE_VERSION: u32 = 1;

/// Network identifier file name for storage validation.
pub(crate) const NETWORK_METADATA_FILE: &str = "network.meta";

/// Storage version file name.
pub(crate) const VERSION_METADATA_FILE: &str = "version.meta";

/// Checks if storage path is accessible with proper permissions.
///
/// This performs comprehensive checks:
/// - Path existence and directory validation
/// - Write permissions verification (skipped for a read-only store)
/// - Backend-specific health checks
///
/// A read-only store is never created and never written to: the check used to
/// create a missing directory and drop a probe file into the store whatever the
/// `ReadOnly` setting said.
pub(crate) fn check_storage_access(
    backend: Option<&str>,
    path: Option<&str>,
    read_only: bool,
) -> Result<()> {
    // If no path specified, nothing to check
    let Some(path_str) = path else {
        return Ok(());
    };

    let path = Path::new(path_str);

    // Check if path exists
    if path.exists() {
        // Validate it's a directory
        if !path.is_dir() {
            anyhow::bail!("Storage path exists but is not a directory: {path_str}");
        }

        // Check read permissions
        if let Err(e) = std::fs::read_dir(path) {
            anyhow::bail!("Storage directory is not readable: {path_str} - {e}");
        }

        // Check write permissions with actual file operation
        if !read_only {
            let test_file = path.join(".write_test");
            if let Err(e) = std::fs::write(&test_file, b"test") {
                anyhow::bail!("Storage directory is not writable: {path_str} - {e}");
            }

            // Clean up test file
            if let Err(e) = std::fs::remove_file(&test_file) {
                warn!("Failed to remove test file: {e}");
            }
        }

        info!("Storage path validated: {path_str}");
    } else if read_only {
        anyhow::bail!("Storage path does not exist: {path_str}");
    } else {
        // Try to create directory with parents
        std::fs::create_dir_all(path)
            .with_context(|| format!("Failed to create storage directory: {path_str}"))?;

        info!("Created storage directory: {path_str}");
    }

    // Backend-specific health checks. LevelDB is deliberately absent: no
    // LevelDB StoreProvider implementation exists in neo-storage, so it is
    // not an accepted backend (see `select_store_provider`).
    if let Some(backend_name) = backend {
        match backend_name.to_ascii_lowercase().as_str() {
            "rocksdb" => {
                // Check for lock files
                let lock_file = path.join("LOCK");
                if lock_file.exists() {
                    warn!(
                        "Database lock file exists at {}. If no other process is using it, \
                         the previous session may have crashed. Remove the lock file manually \
                         or let the database recover automatically.",
                        lock_file.display()
                    );
                }

                // Check for corruption indicators
                let current_file = path.join("CURRENT");
                if current_file.exists()
                    && let Ok(content) = std::fs::read_to_string(&current_file)
                    && content.trim().is_empty()
                {
                    warn!("CURRENT file is empty, database may be corrupted");
                }
            }
            "mdbx" | "hybrid" | "tiered-mdbx" => {
                let lock_file = path.join("mdbx.lck");
                if lock_file.exists() {
                    info!(
                        "MDBX lock file present at {}; active readers/writers will coordinate via MVCC",
                        lock_file.display()
                    );
                }
            }
            "memory" => {
                // Memory backend doesn't persist to disk
                warn!("Using memory backend - all data will be lost on restart");
            }
            _ => {}
        }
    }

    Ok(())
}

/// Validates that storage network matches protocol settings.
///
/// This ensures that a storage directory is not accidentally used with
/// a different network, which would cause consensus failures.
pub(crate) fn check_storage_network(
    path: &str,
    expected_network: u32,
    read_only: bool,
) -> Result<()> {
    let path = Path::new(path);

    // If storage doesn't exist, nothing to validate
    if !path.exists() {
        return Ok(());
    }

    let metadata_file = path.join(NETWORK_METADATA_FILE);

    if metadata_file.exists() {
        // Read and validate existing network
        let content = std::fs::read_to_string(&metadata_file)
            .with_context(|| format!("Failed to read network metadata from {}", path.display()))?;

        let stored_network: u32 = content
            .trim()
            .parse()
            .with_context(|| format!("Invalid network metadata in {}", metadata_file.display()))?;

        if stored_network != expected_network {
            anyhow::bail!(
                "Storage network mismatch at {}: expected network {expected_network}, found network {stored_network}. \
                 This storage directory belongs to a different network. \
                 Use --storage to specify a different location or --network-magic to match the stored network.",
                path.display()
            );
        }

        info!("Storage network validated: network {expected_network}");
    } else if !read_only {
        // Write network identifier for future validation
        std::fs::write(&metadata_file, expected_network.to_string()).with_context(|| {
            format!(
                "Failed to write network metadata to {}",
                metadata_file.display()
            )
        })?;

        info!("Initialized storage network metadata: network {expected_network}");
    }

    // Also check storage version
    let version_file = path.join(VERSION_METADATA_FILE);
    let version_file_exists = version_file.exists();
    if version_file_exists
        && let Ok(content) = std::fs::read_to_string(&version_file)
        && let Ok(stored_version) = content.trim().parse::<u32>()
        && stored_version != STORAGE_VERSION
    {
        warn!(
            "Storage version mismatch: expected {STORAGE_VERSION}, found {stored_version}. Migration may be required."
        );
    } else if !version_file_exists
        && !read_only
        && let Err(e) = std::fs::write(&version_file, STORAGE_VERSION.to_string())
    {
        warn!("Failed to write version metadata: {e}");
    }

    Ok(())
}

/// Refuses a store whose block 0 is not the genesis block of `settings`.
///
/// [`check_storage_network`] trusts its marker file, and writes one naming
/// the configured network into a directory that has none. A store of another
/// network that lost its marker would then be taken for this network's, and
/// the genesis block would be persisted over its own block 0. The store is the
/// authority, so it is opened read-only first. Only the block 0 mismatch is an
/// error here: a store that cannot be inspected is left to the regular open,
/// which reports the reason.
#[cfg(any(feature = "full", feature = "mdbx"))]
pub(crate) fn check_storage_genesis(path: &str, settings: &ProtocolSettings) -> Result<()> {
    let path = Path::new(path);
    let store: std::sync::Arc<dyn Store> = if path.join("mdbx.dat").exists() {
        #[cfg(feature = "mdbx")]
        {
            let config = StorageConfig {
                path: path.to_path_buf(),
                read_only: true,
                ..Default::default()
            };
            let Ok(store) =
                MdbxStoreProvider::new(MdbxConfig::from_storage_config(config)).get_store("")
            else {
                return Ok(());
            };
            store
        }
        #[cfg(not(feature = "mdbx"))]
        {
            return Ok(());
        }
    } else if path.join("CURRENT").exists() {
        #[cfg(feature = "full")]
        {
            let config = StorageConfig {
                path: path.to_path_buf(),
                read_only: true,
                ..Default::default()
            };
            let Ok(store) = RocksDBStoreProvider::new(config).get_store("") else {
                return Ok(());
            };
            store
        }
        #[cfg(not(feature = "full"))]
        {
            return Ok(());
        }
    } else {
        return Ok(());
    };

    let cache = StoreCache::new_from_snapshot(store.snapshot());
    let genesis = neo_ledger::create_genesis_block(settings).hash();
    let Some(first) = LedgerContract::new()
        .get_block_hash_by_index(&cache, 0)
        .unwrap_or(None)
    else {
        return Ok(());
    };
    if first != genesis {
        anyhow::bail!(
            "Storage genesis mismatch at {}: block 0 is {first}, not this network's genesis block {genesis}. \
             This storage directory holds the chain of another network. \
             Use --storage-path to specify a different location or --network to match the stored chain.",
            path.display()
        );
    }

    Ok(())
}

/// No persistent store exists without the `full` or `mdbx` feature, so there is nothing
/// to check.
#[cfg(not(any(feature = "full", feature = "mdbx")))]
pub(crate) fn check_storage_genesis(_path: &str, _settings: &ProtocolSettings) -> Result<()> {
    Ok(())
}
