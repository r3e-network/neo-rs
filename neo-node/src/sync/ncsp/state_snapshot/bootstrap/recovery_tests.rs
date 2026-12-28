use super::*;
use neo_rpc_server::application_logs::{ApplicationLogsService, ApplicationLogsSettings};
use neo_storage::persistence::providers::MemoryStore;

fn logs(system: &NeoSystem, store: Arc<dyn Store>, height: u32) -> Arc<ApplicationLogsService> {
    let logs = Arc::new(ApplicationLogsService::new(
        ApplicationLogsSettings {
            enabled: true,
            network: system.settings().network,
            ..Default::default()
        },
        store,
    ));
    system
        .add_service::<ApplicationLogsService, _>(logs.clone())
        .unwrap();
    let mut block = Block::new();
    block.header.set_index(height);
    let rows = logs.encode_block_logs(&block, &[]).unwrap();
    logs.commit_external_batch(rows, (height, block.hash()))
        .unwrap();
    assert_eq!(
        logs.inspect_tip(height, &block.hash(), &[])
            .unwrap()
            .watermark,
        Some((height, block.hash()))
    );
    logs
}

#[tokio::test]
async fn retry_keeps_other_application_logs_even_when_rollback_runs() {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    let first = logs(&system, Arc::new(MemoryStore::new()), 3);
    crate::sync::ncsp::mark_test_import_interrupted(&system);
    let other = logs(&system, Arc::new(MemoryStore::new()), 6);
    let result = prepare_import(&system, true);
    // Both compact and indexed restores share this error cleanup path.
    rollback_incomplete_ncsp_import(&system);
    assert_eq!(other.last_indexed_height(), Some(6));
    assert_eq!(first.last_indexed_height(), Some(3));
    assert!(result.is_err());
    assert!(has_incomplete_ncsp_import(&system.store()));
    system
        .add_service::<ApplicationLogsService, _>(first.clone())
        .unwrap();
    prepare_import(&system, true).unwrap();
    assert_eq!(first.last_indexed_height(), None);
    assert_eq!(other.last_indexed_height(), Some(6));
    finish_import(&system.store(), None).unwrap();
}

#[tokio::test]
async fn legacy_marker_does_not_authorize_discarding_unidentified_indexes() {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    mark_ncsp_import_in_progress(&system.store()).unwrap();
    let owner = logs(&system, Arc::new(MemoryStore::new()), 8);
    let result = prepare_import(&system, false);
    assert_eq!(owner.last_indexed_height(), Some(8));
    assert!(result.is_err());
    assert!(has_incomplete_ncsp_import(&system.store()));
}

#[tokio::test]
#[cfg(feature = "mdbx")]
async fn interrupted_mdbx_restore_can_reopen_only_the_original_index() {
    use neo_storage::persistence::{
        providers::mdbx::{MdbxConfig, MdbxStore},
        storage::StorageConfig,
    };

    let temp = tempfile::tempdir().unwrap();
    let open = |folder: &str| -> Arc<dyn Store> {
        let config = MdbxConfig::from_storage_config(StorageConfig {
            path: temp.path().join(folder),
            ..Default::default()
        })
        .with_max_map_size(128 * 1024 * 1024);
        Arc::new(MdbxStore::open(&config).unwrap())
    };
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    logs(&system, open("attached"), 3);
    crate::sync::ncsp::mark_test_import_interrupted(&system);
    let other = logs(&system, open("unrelated"), 9);
    let err = prepare_import(&system, true).unwrap_err();
    assert!(
        err.to_string().contains("recovery database mismatch"),
        "{err:#}"
    );
    assert_eq!(other.last_indexed_height(), Some(9));

    // The old service and its database handle have both been dropped.
    let reopened = Arc::new(ApplicationLogsService::new(
        ApplicationLogsSettings {
            enabled: true,
            network: system.settings().network,
            ..Default::default()
        },
        open("attached"),
    ));
    system
        .add_service::<ApplicationLogsService, _>(reopened.clone())
        .unwrap();
    prepare_import(&system, true).unwrap();
    assert_eq!(reopened.last_indexed_height(), None);
    assert_eq!(other.last_indexed_height(), Some(9));
    finish_import(&system.store(), None).unwrap();
}

#[tokio::test]
async fn legacy_marker_can_still_retry_without_any_plugin_data() {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    mark_ncsp_import_in_progress(&system.store()).unwrap();
    prepare_import(&system, false).unwrap();
    assert!(has_incomplete_ncsp_import(&system.store()));
    finish_import(&system.store(), None).unwrap();
    assert!(!has_incomplete_ncsp_import(&system.store()));
}
