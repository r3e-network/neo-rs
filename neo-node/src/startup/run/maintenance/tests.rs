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
    let err = initialize_chain_and_run_maintenance(&cli, &config, false, &system, None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("package SHA-256"), "{err:#}");
    assert!(!has_genesis(&system));

    // Hand off to the downloader without creating an unverified H0 ledger.
    cli.no_fast_sync = false;
    cli.fast_sync = true;
    assert!(
        !initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None)
            .await
            .unwrap()
    );
    assert!(!has_genesis(&system));

    let tmp = tempfile::tempdir().unwrap();
    cli.fast_sync = false;
    cli.import_only = true;
    cli.import_ncsp = Some(tmp.path().join("missing.ncsp"));
    let err = initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None)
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
    let err = initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None)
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
    let err = initialize_chain_and_run_maintenance(&cli, &config, false, &system, None, None)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("nonempty StateReads"));
    assert!(!has_genesis(&system));

    crate::sync::ncsp::mark_test_import_interrupted(&system);
    for source in [None, Some("blocks.acc".into())] {
        cli.import_acc = source;
        let err = initialize_chain_and_run_maintenance(&cli, &config, false, &system, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("incomplete"));
    }
    cli.import_acc = None;
    cli.fast_sync = true;
    // Only advance to the download phase. No network, and no writes until
    // the importer verifies the package and its destination.
    assert!(
        !initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None)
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
        let err = initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains(service), "{err:#}");
        assert!(!has_genesis(&system));
    }
    let config: NodeConfig = toml::from_str("[fast_sync]\ntrust_indexes = true").unwrap();
    assert!(
        !initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None)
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
    let err = initialize_chain_and_run_maintenance(&cli, &config, true, &system, None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("TokensTracker"), "{err:#}");
    assert!(!has_genesis(&system));
    // An inactive policy must not change ordinary boot with an optional tracker.
    let offline = NodeCli::parse_from(["neo-node", "--no-fast-sync"]);
    assert!(
        !initialize_chain_and_run_maintenance(&offline, &config, false, &system, None, None)
            .await
            .unwrap()
    );
    assert!(has_genesis(&system));
    assert_eq!(std::fs::read(record).unwrap(), b"legacy");
}
