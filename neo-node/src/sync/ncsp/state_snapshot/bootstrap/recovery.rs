//! An unfinished import may discard only its own partially populated stores.
//! This binding is local metadata. It is never included in exported NCSP rows.

use super::*;
use anyhow::{Context, ensure};
use neo_rpc_server::{
    application_logs::ApplicationLogsService, tokens_tracker::TokensTrackerService,
};
use sha2::{Digest, Sha256};

// Identity within this attempt, separate from the path-sensitive durable
// recovery binding. An index must never be cleared through another handle.
#[derive(PartialEq, Eq)]
enum Database {
    #[cfg(unix)]
    File(u64, u64),
    #[cfg(not(unix))]
    File(std::path::PathBuf),
    Memory(usize),
}

fn identify(digest: &mut Sha256, store: &Arc<dyn Store>) -> Result<Database> {
    if let Some(path) = store.database_file() {
        let path = path
            .canonicalize()
            .context("locate NCSP recovery database")?;
        let info = path.metadata().context("stat NCSP recovery database")?;
        ensure!(info.is_file(), "expected an NCSP database file");
        let name = path.as_os_str().as_encoded_bytes();
        digest.update([1]);
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name);
        // Reopening the same database preserves these fields across writes.
        // A different database installed at the old path must not inherit a wipe.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            digest.update(info.dev().to_le_bytes());
            digest.update(info.ino().to_le_bytes());
            Ok(Database::File(info.dev(), info.ino()))
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            digest.update(info.creation_time().to_le_bytes());
        }
        #[cfg(not(unix))]
        Ok(Database::File(path))
    } else {
        // Memory stores have no persistent identity. Never treat a pointer from
        // a previous process as evidence of ownership after a restart.
        static SESSION: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
        digest.update([2]);
        digest.update(SESSION.get_or_init(rand::random));
        let address = Arc::as_ptr(store).cast::<()>().addr();
        digest.update(address.to_le_bytes());
        Ok(Database::Memory(address))
    }
}

pub(super) fn binding(system: &NeoSystem, previous: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut digest = Sha256::new()
        .chain_update(b"neo-rs:NCSP:recovery:v2\0")
        .chain_update(system.settings().network.to_le_bytes())
        .chain_update(system.genesis_block().hash().to_array());
    let mut seen = vec![identify(&mut digest, &system.store())?];
    let indexes = [
        system
            .get_service::<ApplicationLogsService>()?
            .map(|s| s.store()),
        system
            .get_service::<TokensTrackerService>()?
            .map(|s| s.store()),
        system.state_reads().persistent_store(),
    ];
    for store in indexes {
        if let Some(store) = store {
            // Previous releases only stored [1]. In that case there is no
            // ownership evidence for any nonempty plugin database.
            if previous == Some(&[1]) {
                ensure!(
                    store
                        .try_snapshot()?
                        .seek_limited_bytes(
                            None,
                            None,
                            neo_storage::persistence::SeekDirection::Forward,
                            1,
                        )
                        .is_empty(),
                    "old NCSP marker cannot identify existing indexes; use empty plugin stores"
                );
            }
            let database = identify(&mut digest, &store)?;
            ensure!(
                !seen.contains(&database),
                "NCSP requires distinct databases for the ledger and each index"
            );
            seen.push(database);
        } else {
            digest.update([0]);
        }
    }
    let mut value = vec![2];
    value.extend_from_slice(&digest.finalize());
    if let Some(old) = previous {
        ensure!(
            old == [1] || old == value,
            "NCSP recovery database mismatch; restore the original network, storage and plugin paths"
        );
    }
    Ok(value)
}

pub(super) fn ensure_rollback_owner(system: &NeoSystem) -> Result<()> {
    let current = marker(&system.store())?.context("missing NCSP import marker")?;
    binding(system, Some(current.value()))?;
    Ok(())
}

pub(super) fn marker(store: &Arc<dyn Store>) -> Result<Option<StorageItem>> {
    store
        .try_get_checked(&ncsp_import_sentinel_key())
        .context("read NCSP import marker")
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_rpc_server::application_logs::ApplicationLogsSettings;
    use neo_storage::persistence::providers::MemoryStore;

    #[tokio::test]
    async fn recovery_binding_requires_distinct_primary_and_plugin_stores() {
        let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
        let data: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let attach = |logs| {
            system
                .add_service::<ApplicationLogsService, _>(Arc::new(ApplicationLogsService::new(
                    ApplicationLogsSettings {
                        enabled: true,
                        network: system.settings().network,
                        ..Default::default()
                    },
                    logs,
                )))
                .unwrap();
        };
        attach(system.store());
        assert!(
            binding(&system, None)
                .unwrap_err()
                .to_string()
                .contains("distinct")
        );
        attach(data.clone());
        system.state_reads().set_persistent_store(data);
        assert!(
            binding(&system, None)
                .unwrap_err()
                .to_string()
                .contains("distinct")
        );
        // StateReads is assigned once. Move the log service to its own store.
        attach(Arc::new(MemoryStore::new()));
        let record = binding(&system, None).unwrap();
        assert_eq!(record, binding(&system, Some(&record)).unwrap());
        assert!(!has_incomplete_ncsp_import(&system.store()));
        system.shutdown().await.unwrap();
    }
}
