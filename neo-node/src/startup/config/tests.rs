use super::*;
use neo_storage::persistence::providers::MemoryStoreProvider;
use neo_storage::persistence::store::Store;
use neo_storage::types::StorageKey;
use neo_system::NeoSystem;
use std::path::{Path, PathBuf};

#[test]
fn logging_without_any_sink_is_flagged() {
    let mut logging = crate::config::LoggingSection::default();
    assert!(logging.console_output && !logging.file_enabled);
    assert!(!logging_discards_everything(&logging));

    logging.console_output = false;
    assert!(logging_discards_everything(&logging));

    // A file log, or logging switched off on purpose, is not a mistake.
    logging.file_enabled = true;
    assert!(!logging_discards_everything(&logging));
    logging.file_enabled = false;
    logging.active = false;
    assert!(!logging_discards_everything(&logging));
}

#[test]
fn a_max_file_size_that_is_not_a_size_is_flagged() {
    let mut logging = crate::config::LoggingSection::default();
    assert!(logging_warnings(&logging).is_empty());

    // Unset, and every size the file sink reads, is the profile's choice.
    for size in ["", "  ", "0", "100MB", "1.5 GB", "512kb"] {
        logging.max_file_size = Some(size.to_string());
        assert!(logging_warnings(&logging).is_empty(), "{size:?}");
    }

    logging.max_file_size = Some("100 MB/day".to_string());
    let warnings = logging_warnings(&logging);
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("max_file_size = \"100 MB/day\""),
        "{}",
        warnings[0]
    );
    assert!(warnings[0].contains("default of 50 MB"), "{}", warnings[0]);
}

fn test_storage_config(path: PathBuf) -> StorageConfig {
    StorageConfig {
        path,
        ..StorageConfig::default()
    }
}

/// Exercises a concrete store behind `Arc<dyn Store>` with a write/read
/// round-trip so the assertions verify real backend behavior, not just
/// that a provider object was returned.
///
/// Writes go through `Arc::get_mut`, which is valid here because the
/// store was just created and holds a sole reference.
fn assert_store_roundtrip(store: std::sync::Arc<dyn Store>) {
    let mut store = store;
    let key = StorageKey::new(11, b"t11-probe".to_vec());
    {
        let writer =
            std::sync::Arc::get_mut(&mut store).expect("sole store reference for write access");
        writer
            .put(key.to_array(), b"t11-value".to_vec())
            .expect("store put must succeed");
    }
    let value = store
        .try_get(&key)
        .expect("written key must be readable")
        .to_value();
    assert_eq!(value, b"t11-value".to_vec());
}

#[test]
fn a_read_only_store_is_neither_created_nor_written() {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    let text = |name: &str| tmp.path().join(name).to_string_lossy().to_string();

    let missing = text("missing");
    assert!(check_storage_access(None, Some(&missing), true).is_err());
    assert!(!Path::new(&missing).exists());

    let existing = text("store");
    std::fs::create_dir(&existing).expect("store directory");
    check_storage_access(None, Some(&existing), true).expect("read-only check");
    assert_eq!(std::fs::read_dir(&existing).expect("entries").count(), 0);

    // A writable store is probed, and the probe is removed again.
    check_storage_access(None, Some(&existing), false).expect("writable check");
    assert_eq!(std::fs::read_dir(&existing).expect("entries").count(), 0);

    let created = text("created");
    check_storage_access(None, Some(&created), false).expect("created check");
    assert!(Path::new(&created).is_dir());
}

#[test]
fn storage_size_warnings_flag_byte_counts_in_mib_fields() {
    let mut storage = crate::config::StorageSection::default();
    assert!(
        storage_size_warnings(&storage).is_empty(),
        "unset sizes are fine"
    );

    storage.cache_size = Some(2048);
    storage.row_cache_size = Some(256);
    storage.write_buffer_size = Some(256);
    assert!(
        storage_size_warnings(&storage).is_empty(),
        "MiB values are fine"
    );

    // The byte counts a shipped profile once carried in these MiB fields.
    storage.cache_size = Some(2_147_483_648);
    storage.write_buffer_size = Some(268_435_456);
    let warnings = storage_size_warnings(&storage);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].contains("cache_size = 2147483648"),
        "{}",
        warnings[0]
    );
    assert!(
        warnings[1].contains("write_buffer_size = 268435456"),
        "{}",
        warnings[1]
    );

    storage.row_cache_size = Some(u32::MAX);
    assert_eq!(storage_size_warnings(&storage).len(), 3);
}

#[test]
fn memory_backend_delegates_to_default_provider() {
    // The memory contract: Ok(None) is the documented delegation signal;
    // NeoSystem construction resolves it to the MemoryStoreProvider that
    // StoreFactory registers by default.
    let provider = select_store_provider(
        Some("memory"),
        test_storage_config(PathBuf::from("./irrelevant")),
    )
    .expect("memory backend selection must succeed");
    assert!(provider.is_none());

    // No backend configured defaults to memory as well.
    let provider = select_store_provider(None, test_storage_config(PathBuf::from("./irrelevant")))
        .expect("default backend selection must succeed");
    assert!(provider.is_none());
}

#[test]
fn memory_delegation_target_constructs_real_store() {
    // Verifies the delegation target is a real, working provider rather
    // than a stub, so the Ok(None) contract cannot mask a missing backend.
    let provider = MemoryStoreProvider::new();
    assert_eq!(provider.name(), "Memory");
    let store = provider
        .get_store("")
        .expect("memory store construction must succeed");
    assert_store_roundtrip(store);
}

#[cfg(feature = "full")]
#[test]
fn rocksdb_backend_constructs_real_persistent_provider() {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = test_storage_config(dir.path().to_path_buf());
    // The provider records a weak handle of every store it opens for the
    // checkpoint backups. It is dropped before the round-trip, because the
    // write needs the store as the sole reference, weak ones included.
    let store = {
        let provider = select_store_provider(Some("rocksdb"), config)
            .expect("rocksdb backend must select with the full feature")
            .expect("rocksdb backend must construct a concrete provider");
        assert_eq!(provider.name(), "RocksDBStore");
        provider
            .get_store(dir.path().to_str().expect("utf-8 temp path"))
            .expect("rocksdb store construction must succeed")
    };
    assert_store_roundtrip(store);
    // The store is dropped before the temp dir (reverse declaration order),
    // which is required on Windows to release the database files.
}

#[cfg(feature = "full")]
#[tokio::test(flavor = "multi_thread")]
async fn rocksdb_system_persists_and_rehydrates_genesis_across_restart() {
    use neo_native_contracts::ledger_contract::LedgerContract;
    use neo_storage::persistence::StoreCache;

    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().to_str().expect("utf-8 temp path").to_string();
    let expected_genesis_hash = {
        let provider = select_store_provider(
            Some("rocksdb"),
            test_storage_config(dir.path().to_path_buf()),
        )
        .expect("select RocksDB")
        .expect("concrete RocksDB provider");
        let system = NeoSystem::new(
            ProtocolSettings::default(),
            Some(std::sync::Arc::from(provider)),
            Some(path.clone()),
        )
        .expect("create system with RocksDB");
        let hash = system.genesis_block().hash();
        assert_eq!(system.current_block_index(), 0);
        let system_weak = std::sync::Arc::downgrade(&system);
        let context_weak = std::sync::Arc::downgrade(&system.context());
        let store_weak = std::sync::Arc::downgrade(&system.store());
        system.shutdown().await.expect("shut down first system");
        assert_eq!(system_weak.strong_count(), 0, "system must be released");
        assert_eq!(context_weak.strong_count(), 0, "context must be released");
        assert_eq!(store_weak.strong_count(), 0, "RocksDB must be released");
        hash
    };

    // Inspect the reopened database before constructing another system so
    // this assertion cannot be satisfied by a hidden in-memory substitute.
    {
        let provider = select_store_provider(
            Some("rocksdb"),
            test_storage_config(dir.path().to_path_buf()),
        )
        .expect("reselect RocksDB")
        .expect("concrete RocksDB provider");
        let store = provider.get_store(&path).expect("reopen RocksDB directly");
        let cache = StoreCache::new_from_snapshot(store.snapshot());
        assert!(LedgerContract::new().contains_block(&cache, &expected_genesis_hash));
    }

    let provider = select_store_provider(
        Some("rocksdb"),
        test_storage_config(dir.path().to_path_buf()),
    )
    .expect("reselect RocksDB for system")
    .expect("concrete RocksDB provider");
    let system = NeoSystem::new(
        ProtocolSettings::default(),
        Some(std::sync::Arc::from(provider)),
        Some(path),
    )
    .expect("reopen system with persisted RocksDB state");
    assert_eq!(system.block_hash_at(0), Some(expected_genesis_hash));
    assert_eq!(system.current_block_index(), 0);
    system.shutdown().await.expect("shut down reopened system");
}

#[cfg(feature = "full")]
#[test]
fn storage_genesis_check_refuses_the_chain_of_another_network() {
    use neo_native_contracts::ledger_contract::LedgerContract;

    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().to_str().expect("utf-8 temp path").to_string();
    let other_network = ProtocolSettings::testnet();
    let settings = ProtocolSettings::mainnet();
    let foreign = neo_ledger::create_genesis_block(&other_network).hash();

    // Neither a directory that does not exist nor an empty one holds a
    // chain that could disagree, and nothing is created for either.
    check_storage_genesis(&format!("{path}/missing"), &settings).expect("absent directory");
    check_storage_genesis(&path, &settings).expect("empty directory");
    assert_eq!(
        std::fs::read_dir(&path).expect("empty directory").count(),
        0,
        "nothing may be written into an empty directory"
    );

    // A store holding block 0 of another network, without a marker file.
    let store = select_store_provider(
        Some("rocksdb"),
        test_storage_config(dir.path().to_path_buf()),
    )
    .expect("select RocksDB")
    .expect("concrete RocksDB provider")
    .get_store(&path)
    .expect("open RocksDB store");
    {
        let key = StorageKey::create_with_uint32(
            LedgerContract::ID,
            neo_native_contracts::ledger_contract::PREFIX_BLOCK_HASH,
            0,
        );
        let mut snapshot = store.snapshot();
        let snapshot = std::sync::Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
        snapshot
            .put_sync(key.to_array(), foreign.to_array().to_vec())
            .expect("stage block 0");
        snapshot.try_commit().expect("commit block 0");
    }
    drop(store);

    // The store is the authority: its own network is accepted...
    check_storage_genesis(&path, &other_network).expect("the store's own genesis");
    // ...and any other one is refused before anything is written.
    let Err(err) = check_storage_genesis(&path, &settings) else {
        panic!("a store of another network must be refused")
    };
    let message = format!("{err:#}");
    assert!(
        message.contains(&foreign.to_string()) && message.contains("another network"),
        "the error must name the stored block 0: {message}"
    );
    assert!(
        !dir.path().join(NETWORK_METADATA_FILE).exists(),
        "the check must not write the network marker"
    );
    let listing = || {
        let mut entries: Vec<_> = std::fs::read_dir(&path)
            .expect("store directory")
            .map(|entry| {
                let entry = entry.expect("directory entry");
                let len = entry.metadata().expect("entry metadata").len();
                (entry.file_name(), len)
            })
            .collect();
        entries.sort();
        entries
    };
    let before = listing();
    check_storage_genesis(&path, &other_network).expect("read-only re-check");
    assert_eq!(
        listing(),
        before,
        "a read-only inspection must leave the store directory as it was"
    );
}

#[cfg(not(feature = "full"))]
#[test]
fn rocksdb_backend_fails_closed_without_full_feature() {
    // A silent Ok would reintroduce the production bug this function
    // exists to fix: a node configured for persistent storage quietly
    // running on an ephemeral store.
    let Err(err) = select_store_provider(
        Some("rocksdb"),
        test_storage_config(PathBuf::from("./data")),
    ) else {
        panic!("rocksdb without the full feature must fail closed")
    };
    let message = format!("{err:#}");
    assert!(
        message.contains("full"),
        "error must explain the missing feature: {message}"
    );
    assert!(
        message.contains("memory"),
        "error must name the fallback alternative: {message}"
    );
}

#[test]
fn leveldb_backend_fails_closed() {
    // No LevelDB StoreProvider implementation exists in neo-storage; the
    // option must be rejected instead of silently degrading to memory.
    let Err(err) = select_store_provider(
        Some("leveldb"),
        test_storage_config(PathBuf::from("./data")),
    ) else {
        panic!("leveldb backend must fail closed")
    };
    let message = format!("{err:#}");
    assert!(
        message.contains("leveldb"),
        "error must name the rejected backend: {message}"
    );
}

#[test]
fn unknown_backend_fails_closed() {
    let Err(err) =
        select_store_provider(Some("sqlite"), test_storage_config(PathBuf::from("./data")))
    else {
        panic!("unknown backend must fail closed")
    };
    let message = format!("{err:#}");
    assert!(
        message.contains("sqlite"),
        "error must name the unknown backend: {message}"
    );
    assert!(
        message.contains("memory") && message.contains("rocksdb"),
        "error must list the supported backends: {message}"
    );
}

#[test]
fn select_store_provider_accepts_case_insensitive_backend_names() {
    let memory = select_store_provider(Some("Memory"), test_storage_config(PathBuf::from("./m")))
        .expect("case-insensitive memory backend should be accepted");
    assert!(memory.is_none());

    let memory_upper =
        select_store_provider(Some("MEMORY"), test_storage_config(PathBuf::from("./m")))
            .expect("uppercase MEMORY backend should be accepted");
    assert!(memory_upper.is_none());
}
