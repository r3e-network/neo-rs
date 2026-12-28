use super::*;
use neo_rpc_server::application_logs::{ApplicationLogsService, ApplicationLogsSettings};
use neo_storage::persistence::providers::MemoryStore;

#[cfg(feature = "mdbx")]
mod cold;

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
    let block = if height == 0 {
        (*system.genesis_block()).clone()
    } else {
        let mut block = Block::new();
        block.header.set_index(height);
        block
    };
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

// Exercise the same cleanup as a rejected v3 tail. A pre-existing index must
// never be claimed by a fresh import, even temporarily.
fn abort_compact_import(system: &Arc<NeoSystem>) -> Result<()> {
    let result = prepare_import(system, false);
    if has_incomplete_ncsp_import(&system.store()) {
        rollback_incomplete_ncsp_import(system);
    }
    result
}

#[tokio::test]
async fn fresh_compact_import_preserves_existing_logs_at_genesis() {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    let original = logs(&system, Arc::new(MemoryStore::new()), 6);
    let result = abort_compact_import(&system);
    assert_eq!(original.last_indexed_height(), Some(6));
    assert!(result.unwrap_err().to_string().contains("ApplicationLogs"));
    assert!(!has_incomplete_ncsp_import(&system.store()));
    assert!(LedgerContract::new().contains_block(
        &system.try_read_snapshot().unwrap(),
        &system.genesis_block().hash()
    ));
}

#[tokio::test]
async fn fresh_compact_import_refuses_genesis_logs_with_a_later_anchor() {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    let original = logs(&system, Arc::new(MemoryStore::new()), 0);
    let hash = UInt256::from([7; 32]);
    original.record_ncsp_anchor(7, &hash).unwrap();
    let result = abort_compact_import(&system);
    assert!(
        original
            .inspect_tip(7, &hash, &[])
            .unwrap()
            .unexecuted_anchor
    );
    assert!(result.unwrap_err().to_string().contains("ApplicationLogs"));
    assert!(!has_incomplete_ncsp_import(&system.store()));
}

#[tokio::test]
async fn fresh_compact_import_preserves_existing_token_checkpoint() {
    use neo_rpc_server::tokens_tracker::{TokensTrackerService, TokensTrackerSettings};

    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    let tracker = Arc::new(TokensTrackerService::new(
        TokensTrackerSettings {
            network: system.settings().network,
            ..Default::default()
        },
        Arc::new(MemoryStore::new()),
    ));
    system
        .add_service::<TokensTrackerService, _>(tracker.clone())
        .unwrap();
    let hash = UInt256::from([2; 32]);
    tracker
        .commit_external_deltas_with_tip(Default::default(), 2, Some(hash))
        .unwrap();
    let result = abort_compact_import(&system);
    assert!(
        tracker
            .try_persisted_checkpoint()
            .unwrap()
            .is_some_and(|c| c.verifies(system.settings().network, 2, hash))
    );
    assert!(result.unwrap_err().to_string().contains("TokensTracker"));
    assert!(!has_incomplete_ncsp_import(&system.store()));
}

#[tokio::test]
async fn fresh_compact_import_preserves_existing_state_reads() {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    let reads = system.state_reads();
    reads.set_persistent_store(Arc::new(MemoryStore::new()));
    reads.set_enabled(true);
    reads.commit_empty_blocks([0, 1]);
    let result = abort_compact_import(&system);
    assert_eq!(reads.contiguous_completed_height(), Some(1));
    reads.reload_snapshot(1).unwrap();
    assert!(result.unwrap_err().to_string().contains("StateReads"));
    assert!(!has_incomplete_ncsp_import(&system.store()));
}

#[tokio::test]
async fn compact_import_accepts_matching_genesis_and_retries_only_with_its_original_indexes() {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    let original = logs(&system, Arc::new(MemoryStore::new()), 0);
    system.state_reads().set_enabled(true); // v3 supports memory-only reads.
    prepare_import(&system, false).unwrap();
    assert_eq!(original.last_indexed_height(), Some(0));

    // Even another valid H0 index must not inherit permission to reset.
    let replacement = logs(&system, Arc::new(MemoryStore::new()), 0);
    let err = abort_compact_import(&system).unwrap_err();
    assert!(err.to_string().contains("recovery database mismatch"));
    assert!(has_incomplete_ncsp_import(&system.store()));
    assert_eq!(replacement.last_indexed_height(), Some(0));
    assert_eq!(original.last_indexed_height(), Some(0));

    system
        .add_service::<ApplicationLogsService, _>(original.clone())
        .unwrap();
    prepare_import(&system, false).unwrap();
    assert_eq!(original.last_indexed_height(), None);
    assert_eq!(replacement.last_indexed_height(), Some(0));
    finish_import(&system.store(), None).unwrap();
}

#[tokio::test]
async fn fresh_indexed_import_rechecks_attachment_before_replacing_indexes() {
    let system = NeoSystem::new(ProtocolSettings::testnet(), None, None).unwrap();
    let earlier = logs(&system, Arc::new(MemoryStore::new()), 0);
    earlier
        .verify_snapshot_tip(0, &system.genesis_block().hash(), &[])
        .unwrap();
    // A valid earlier preflight cannot authorize the store attached at write
    // time if it no longer matches genesis.
    let attached = logs(&system, Arc::new(MemoryStore::new()), 9);
    let result = prepare_import(&system, true);
    assert_eq!(attached.last_indexed_height(), Some(9));
    assert_eq!(earlier.last_indexed_height(), Some(0));
    assert!(!has_incomplete_ncsp_import(&system.store()));
    assert!(result.unwrap_err().to_string().contains("ApplicationLogs"));
}

#[tokio::test]
async fn fresh_indexed_import_refuses_foreign_genesis_with_matching_magic() {
    // A pinned restore defers genesis persistence until after verification.
    let settings = ProtocolSettings::testnet();
    let mut other = ProtocolSettings::mainnet();
    other.network = settings.network;
    let foreign = neo_execution::ledger::create_genesis_block(&other);
    let system =
        NeoSystem::new_with_state_service_deferring_genesis(settings, None, None, None).unwrap();
    assert_ne!(foreign.hash(), system.genesis_block().hash());
    let ledger = LedgerContract::new();
    {
        let mut cache = StoreCache::new_from_store(system.store(), false);
        ledger
            .store_block_state(cache.data_cache(), &foreign, &[])
            .unwrap();
        ledger
            .set_current_block_state(cache.data_cache(), &foreign.hash(), 0)
            .unwrap();
        cache.commit();
    }
    let result = prepare_import(&system, true);
    assert!(!has_incomplete_ncsp_import(&system.store()));
    assert!(ledger.contains_block(&system.try_read_snapshot().unwrap(), &foreign.hash()));
    assert!(result.unwrap_err().to_string().contains("genesis"));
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
