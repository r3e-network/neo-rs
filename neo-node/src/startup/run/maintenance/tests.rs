use super::*;
use clap::Parser;
use neo_execution::LedgerContract;
use neo_storage::persistence::providers::MemoryStore;

fn has_genesis(system: &NeoSystem) -> bool {
    LedgerContract::new().contains_block(
        &system.try_read_snapshot().unwrap(),
        &system.genesis_block().hash(),
    )
}

#[cfg(feature = "mdbx")]
mod offline_backup {
    use super::*;
    use crate::sync::backup::{BACKUP_MANIFEST, read_manifest, restore_backup};
    use neo_storage::persistence::providers::mdbx::MdbxStoreProvider;
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    fn ledger(root: &Path) -> (Arc<NeoSystem>, NodeConfig, PathBuf) {
        let primary = root.join("ledger");
        let mut config =
            NodeConfig::parse_deployment("", Some("testnet"), Some(NodeRole::Consensus)).unwrap();
        config.storage.path = Some(primary.to_str().unwrap().to_owned());
        crate::startup::cli::resolve_role_paths(&mut config);
        let provider = MdbxStoreProvider::from_storage_config(StorageConfig {
            path: primary.clone(),
            ..Default::default()
        });
        let system = NeoSystem::new(
            config.protocol_settings(),
            Some(Arc::new(provider)),
            config.storage.path.clone(),
        )
        .unwrap();
        (system, config, primary.join("ConsensusState"))
    }

    fn save_context(system: &NeoSystem, path: &Path) {
        let store = system
            .store_provider()
            .get_store(path.to_str().unwrap())
            .unwrap();
        let mut snapshot = store.snapshot();
        let writer = Arc::get_mut(&mut snapshot).unwrap();
        writer
            .put_sync(vec![0xf4], b"test context".to_vec())
            .unwrap();
        writer.try_commit_durable().unwrap();
        // Leave no strong handle for checkpoint_all to find on its own.
    }

    async fn backup(system: &Arc<NeoSystem>, config: &NodeConfig, target: &Path) -> Result<bool> {
        let mut cli = NodeCli::parse_from(["neo-node"]);
        cli.backup_dir = Some(target.to_path_buf());
        let dbft_settings = config.dbft_settings(system.settings())?;
        let result = initialize_chain_and_run_maintenance(
            &cli,
            config,
            false,
            system,
            config.storage.path.as_deref(),
            None,
            dbft_settings.as_ref(),
        )
        .await;
        assert!(system.local_node_handle().is_closed());
        assert!(
            system
                .get_service::<crate::consensus::DbftConsensusController>()
                .unwrap()
                .is_none()
        );
        result
    }

    #[tokio::test]
    async fn restores_existing_dbft_context_without_starting_consensus() {
        let tmp = tempfile::tempdir().unwrap();
        let (system, config, recovery) = ledger(tmp.path());
        save_context(&system, &recovery);
        let target = tmp.path().join("backup");
        assert!(backup(&system, &config, &target).await.unwrap());
        let manifest = read_manifest(&target.join(BACKUP_MANIFEST)).unwrap();
        assert_eq!(manifest["stores"], "ledger,ConsensusState");
        assert_eq!(manifest["store.ConsensusState"], recovery.to_str().unwrap());
        let out = tmp.path().join("restored");
        restore_backup(&target, Some(&out), false).unwrap();
        let copy = system
            .store_provider()
            .get_store(out.join("ConsensusState").to_str().unwrap())
            .unwrap();
        assert_eq!(
            copy.snapshot().try_get(&vec![0xf4]),
            Some(b"test context".to_vec())
        );
    }

    #[tokio::test]
    async fn skips_disabled_ignored_and_never_created_recovery_stores() {
        for (enabled, ignored, existing) in [
            (false, false, true),
            (true, true, true),
            (true, false, false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (system, mut config, path) = ledger(tmp.path());
            let dbft = config.dbft.as_mut().unwrap();
            dbft.enabled = enabled;
            dbft.ignore_recovery_logs = Some(ignored);
            if existing {
                save_context(&system, &path);
            }
            let target = tmp.path().join("backup");
            assert!(backup(&system, &config, &target).await.unwrap());
            let manifest = read_manifest(&target.join(BACKUP_MANIFEST)).unwrap();
            assert_eq!(manifest["stores"], "ledger");
            assert_eq!(path.exists(), existing);
        }
    }

    #[tokio::test]
    async fn rejects_file_recovery_without_creating_an_empty_database() {
        for nested in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (system, config, path) = ledger(tmp.path());
            let file = if nested {
                fs::create_dir(&path).unwrap();
                path.join("consensus.context")
            } else {
                path.clone()
            };
            fs::write(&file, b"test context").unwrap();
            let target = tmp.path().join("backup");
            let err = backup(&system, &config, &target).await.unwrap_err();
            assert!(format!("{err:#}").contains("dBFT"), "{err:#}");
            assert_eq!(fs::read(file).unwrap(), b"test context");
            assert!(!path.join("mdbx.dat").exists());
            assert!(!target.exists());
        }
    }
}

#[tokio::test]
async fn bootstrap_errors_identify_the_selected_source_without_the_package_path() {
    let system = NeoSystem::new_with_state_service_deferring_genesis(
        ProtocolSettings::mainnet(),
        None,
        None,
        None,
    )
    .unwrap();
    let mut config = NodeConfig::default();
    // Reject the inconsistent pin before any network access.
    config.fast_sync.package_sha256 = Some([0x42; 32]);
    for (url, expected) in [
        (None, "https://pub-7f54f8494e324512bd06c0d9fa3d86b8.r2.dev"),
        (
            Some("https://mirror.example:8443/private/chain.ncsp?ticket=example"),
            "https://mirror.example:8443",
        ),
    ] {
        config.fast_sync.url = url.map(str::to_owned);
        let err = run_pre_p2p_bootstrap_syncs(&system, &config, true, None, true, false, false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("fast sync bootstrap failed for {expected}")
        );
        assert!(
            err.root_cause()
                .to_string()
                .contains("--trust-ncsp-indexes")
        );
        assert!(!has_genesis(&system));
    }
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn package_pin_requires_a_verified_source_before_writing_genesis() {
    let system = NeoSystem::new_with_state_service_deferring_genesis(
        ProtocolSettings::testnet(),
        None,
        None,
        None,
    )
    .unwrap();
    let config: NodeConfig = toml::from_str(&format!(
        "[fast_sync]\ntrust_indexes = true\npackage_sha256 = '{}'",
        "ab".repeat(32)
    ))
    .unwrap();
    let mut cli = NodeCli::parse_from(["neo-node", "--no-fast-sync"]);
    let err = initialize_chain_and_run_maintenance(&cli, &config, false, &system, None, None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("package SHA-256"), "{err:#}");
    assert!(!has_genesis(&system));

    // Hand off to the downloader without creating an unverified H0 ledger.
    cli.no_fast_sync = false;
    cli.fast_sync = true;
    assert!(
        !initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None, None)
            .await
            .unwrap()
    );
    assert!(!has_genesis(&system));

    let tmp = tempfile::tempdir().unwrap();
    cli.fast_sync = false;
    cli.import_only = true;
    cli.import_ncsp = Some(tmp.path().join("missing.ncsp"));
    let err = initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None, None)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("failed to verify and import NCSP"),
        "{err:#}"
    );
    assert!(!has_genesis(&system));
    assert!(!crate::sync::ncsp::has_incomplete_ncsp_import(
        &system.store()
    ));
    // An H0 database has no v4 source. Even if the profile enables downloads,
    // an offline backup must never take that as evidence of a completed restore.
    system.persist_genesis_if_absent().unwrap();
    cli.import_ncsp = None;
    cli.import_only = false;
    let backup = tmp.path().join("backup");
    cli.backup_dir = Some(backup.clone());
    let err = initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("package SHA-256"), "{err:#}");
    assert!(has_genesis(&system));
    assert!(!backup.exists());
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupted_ncsp_defers_genesis_only_for_recovery() {
    let system = NeoSystem::new_with_state_service_deferring_genesis(
        ProtocolSettings::testnet(),
        None,
        None,
        None,
    )
    .unwrap();
    let reads = system.state_reads();
    reads.set_enabled(true);
    reads.set_persistent_store(Arc::new(MemoryStore::new()));
    reads.commit_range_batch(1, 6, vec![]).unwrap();
    let config = NodeConfig::default();
    let mut cli = NodeCli::parse_from(["neo-node"]);
    let err = initialize_chain_and_run_maintenance(&cli, &config, false, &system, None, None, None)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("nonempty StateReads"));
    assert!(!has_genesis(&system));

    crate::sync::ncsp::mark_test_import_interrupted(&system);
    for source in [None, Some("blocks.acc".into())] {
        cli.import_acc = source;
        let err =
            initialize_chain_and_run_maintenance(&cli, &config, false, &system, None, None, None)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("incomplete"));
    }
    cli.import_acc = None;
    cli.fast_sync = true;
    // Only advance to the download phase. No network, and no writes until
    // the importer verifies the package and its destination.
    assert!(
        !initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None, None)
            .await
            .unwrap()
    );
    assert!(crate::sync::ncsp::has_incomplete_ncsp_import(
        &system.store()
    ));
    assert!(!has_genesis(&system));
    assert!(reads.get_block(0).is_none());
    assert!(reads.get_block(6).is_some());
}

#[tokio::test]
async fn indexed_bootstrap_requires_explicitly_enabled_services_before_genesis() {
    let system = NeoSystem::new_with_state_service_deferring_genesis(
        ProtocolSettings::testnet(),
        None,
        None,
        None,
    )
    .unwrap();
    let cli = NodeCli::parse_from(["neo-node", "--fast-sync"]);
    for (section, service) in [
        ("tokens_tracker", "TokensTracker"),
        ("application_logs", "ApplicationLogs"),
        ("state_reads", "StateReads"),
    ] {
        let config: NodeConfig = toml::from_str(&format!(
            "[fast_sync]\ntrust_indexes = true\n[{section}]\nenabled = true"
        ))
        .unwrap();
        let err =
            initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None, None)
                .await
                .unwrap_err();
        assert!(err.to_string().contains(service), "{err:#}");
        assert!(!has_genesis(&system));
    }
    let config: NodeConfig = toml::from_str("[fast_sync]\ntrust_indexes = true").unwrap();
    assert!(
        !initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None, None)
            .await
            .unwrap()
    );
    assert!(has_genesis(&system));
}

#[cfg(feature = "mdbx")]
#[tokio::test]
async fn indexed_full_node_refuses_skipped_legacy_tracker_without_touching_it() {
    use neo_storage::persistence::{providers::mdbx::MdbxStoreProvider, storage::StorageConfig};
    let root = tempfile::tempdir().unwrap();
    let legacy = root.path().join("old-tokens");
    std::fs::create_dir(&legacy).unwrap();
    let record = legacy.join("mdbx.dat");
    std::fs::write(&record, b"legacy").unwrap();
    let mut config = NodeConfig::parse_deployment(
        "[tokens_tracker]\nenabled = true\n[fast_sync]\ntrust_indexes = true",
        Some("testnet"),
        Some(NodeRole::Full),
    )
    .unwrap();
    config.tokens_tracker.as_mut().unwrap().db_path = Some(legacy.to_str().unwrap().to_owned());
    let settings = config.protocol_settings();
    let path = root.path().join("primary");
    let provider = MdbxStoreProvider::from_storage_config(StorageConfig {
        path: path.clone(),
        ..Default::default()
    });
    let system = NeoSystem::new_with_state_service_deferring_genesis(
        settings.clone(),
        Some(Arc::new(provider)),
        Some(path.to_str().unwrap().to_owned()),
        None,
    )
    .unwrap();
    assert!(
        maybe_enable_tokens_tracker(&config, &settings, &system)
            .unwrap()
            .is_none()
    );

    let cli = NodeCli::parse_from(["neo-node", "--fast-sync"]);
    let err = initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("TokensTracker"), "{err:#}");
    assert!(!has_genesis(&system));
    // An inactive policy must not change ordinary boot with an optional tracker.
    let offline = NodeCli::parse_from(["neo-node", "--no-fast-sync"]);
    assert!(
        !initialize_chain_and_run_maintenance(&offline, &config, false, &system, None, None, None)
            .await
            .unwrap()
    );
    assert!(has_genesis(&system));
    assert_eq!(std::fs::read(record).unwrap(), b"legacy");
}

#[cfg(feature = "mdbx")]
#[tokio::test]
async fn indexed_plugins_require_matching_legacy_tracker_before_genesis() {
    use neo_storage::persistence::{providers::mdbx::MdbxStoreProvider, storage::StorageConfig};
    use std::fs;

    if !crate::sync::ncsp::indexed::isolated_plugin_test(
        "startup::run::maintenance::tests::indexed_plugins_require_matching_legacy_tracker_before_genesis",
        |root| {
            let dir = root.join("TokensTracker");
            fs::create_dir_all(dir.join("old")).unwrap();
            fs::write(dir.join("old/mdbx.dat"), b"legacy").unwrap();
            let plugin = serde_json::json!({"PluginConfiguration": {
                "Network": ProtocolSettings::testnet().network, "DBPath": "old",
                "EnabledTrackers": ["NEP-17"]
            }});
            fs::write(dir.join("TokensTracker.json"), plugin.to_string()).unwrap();
        },
    ) {
        return;
    }

    let config = NodeConfig::parse_deployment(
        "[fast_sync]\ntrust_indexes = true",
        Some("testnet"),
        Some(NodeRole::Full),
    )
    .unwrap();
    let settings = config.protocol_settings();
    assert!(config.tokens_tracker.is_none());
    let tracker = config.tokens_tracker_settings(&settings).unwrap().unwrap();
    assert_eq!(tracker.network, settings.network);
    assert!(tracker.enabled_nep17());
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("primary");
    let provider = MdbxStoreProvider::from_storage_config(StorageConfig {
        path: path.clone(),
        ..Default::default()
    });
    let system = NeoSystem::new_with_state_service_deferring_genesis(
        settings.clone(),
        Some(Arc::new(provider)),
        Some(path.to_str().unwrap().to_owned()),
        None,
    )
    .unwrap();
    assert!(
        maybe_enable_tokens_tracker(&config, &settings, &system)
            .unwrap()
            .is_none()
    );
    let cli = NodeCli::parse_from(["neo-node", "--fast-sync"]);
    let err = initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("TokensTracker"), "{err:#}");
    assert!(!has_genesis(&system));
    assert_eq!(fs::read("TokensTracker/old/mdbx.dat").unwrap(), b"legacy");
    // An explicitly disabled section takes precedence over plugin discovery.
    let disabled = NodeConfig::parse_deployment(
        "[fast_sync]\ntrust_indexes = true\n[tokens_tracker]\nenabled = false",
        Some("testnet"),
        Some(NodeRole::Full),
    )
    .unwrap();
    assert!(
        !initialize_chain_and_run_maintenance(&cli, &disabled, true, &system, None, None, None)
            .await
            .unwrap()
    );
    assert!(has_genesis(&system));
    system.shutdown().await.unwrap();
}
