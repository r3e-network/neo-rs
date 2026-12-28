//! A committed genesis anchor can outlive its importer before the tip batch.

use super::*;
use neo_storage::persistence::{
    StoreProvider,
    providers::mdbx::{MdbxConfig, MdbxStoreProvider},
    storage::StorageConfig,
};
use neo_system::state_service::{StateServiceSettings, commit_handlers::read_local_root_cursor};
use std::path::Path;

const CUTOFF: u32 = 7;

fn provider(path: &Path) -> Arc<dyn StoreProvider> {
    let config = MdbxConfig::from_storage_config(StorageConfig {
        path: path.to_owned(),
        ..Default::default()
    })
    .with_max_map_size(128 * 1024 * 1024);
    Arc::new(MdbxStoreProvider::new(config))
}

fn ordinary_open(path: &Path) -> Result<Arc<NeoSystem>> {
    Ok(
        NeoSystem::new_with_state_service_deferring_genesis_fast_hydration(
            ProtocolSettings::testnet(),
            Some(provider(path)),
            Some(path.to_str().unwrap().into()),
            None,
        )?,
    )
}

fn import_open(path: &Path) -> Result<Arc<NeoSystem>> {
    let settings = ProtocolSettings::testnet();
    let state = StateServiceSettings {
        full_state: false,
        path: path.join("state_root_verify").to_str().unwrap().to_owned(),
        network: settings.network,
        auto_verify: false,
        max_find_result_items: 100,
        exception_policy: neo_primitives::UnhandledExceptionPolicy::StopPlugin,
    };
    Ok(NeoSystem::new_with_state_service_for_ncsp_import(
        settings,
        Some(provider(path)),
        Some(path.to_str().unwrap().into()),
        Some(state),
        false,
    )?)
}

// As in the first batch of a split ledger import, persist the H0 hash and
// body without publishing the current-block pointer from the final batch.
fn write_first_batch(store: Arc<dyn Store>) {
    let genesis = neo_execution::ledger::create_genesis_block(&ProtocolSettings::testnet());
    let mut cache = StoreCache::new_from_store(store.clone(), false);
    LedgerContract::new()
        .stage_anchor_block_with_vm_states(cache.data_cache(), &genesis, &[])
        .unwrap();
    cache.try_commit().unwrap();
    drop(cache);
    store.try_flush_durable().unwrap();
}

#[tokio::test]
async fn cold_mdbx_import_defers_genesis_on_an_empty_unmarked_store() {
    let root = tempfile::tempdir().unwrap();
    let system = import_open(&root.path().join("chain")).unwrap();
    assert!(!has_incomplete_ncsp_import(&system.store()));
    let ledger = LedgerContract::new();
    assert_eq!(
        ledger
            .get_block_hash_by_index(&system.try_read_snapshot().unwrap(), 0)
            .unwrap(),
        None
    );
    assert_eq!(
        system.state_store_typed().unwrap().unwrap().root_indices(),
        (None, None)
    );
    system.persist_genesis_if_absent().unwrap();
    assert_eq!(
        ledger
            .current_hash(&system.try_read_snapshot().unwrap())
            .unwrap(),
        system.genesis_block().hash()
    );
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_mdbx_import_requires_a_marker_to_skip_a_missing_tip() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("chain");
    let initial = provider(&path).get_store("").unwrap();
    assert!(!has_incomplete_ncsp_import(&initial));
    write_first_batch(initial);

    for open in [ordinary_open, import_open] {
        let err = open(&path).err().expect("a missing tip must stop startup");
        assert!(err.to_string().contains("current-block pointer"), "{err:#}");
    }
    let view = StoreCache::new_from_store(provider(&path).get_store("").unwrap(), true);
    assert!(
        LedgerContract::new()
            .get_block_hash_by_index(&view, 0)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn cold_mdbx_import_recovers_between_genesis_and_tip_batches() {
    // Reopen in a different process so neither a cached environment nor an
    // in-memory handle can carry recovery authority across the restart.
    const WRITER: &str = "NEO_RS_TEST_NCSP_FIRST_BATCH";
    if std::env::var(WRITER).as_deref() == Ok("write") {
        let path = std::env::current_dir().unwrap().join("chain");
        std::fs::create_dir(&path).unwrap();
        let first = ordinary_open(&path).unwrap();
        assert!(!has_incomplete_ncsp_import(&first.store()));
        prepare_import(&first, false).unwrap();
        // Compact imports rebuild the cutoff MPT before the ledger batches.
        let entries = [(StorageKey::new(1, vec![3]).to_array(), vec![4])];
        write_state_entries(&first.store(), &entries).unwrap();
        neo_system::state_service::snap_sync::rebuild_mpt_from_sorted_entries(
            &first.store(),
            CUTOFF,
            false,
            &entries,
        )
        .unwrap();
        write_first_batch(first.store());
        assert!(has_incomplete_ncsp_import(&first.store()));
        first.shutdown().await.unwrap();
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let name = format!(
        "{}::cold_mdbx_import_recovers_between_genesis_and_tip_batches",
        module_path!().split_once("::").unwrap().1
    );
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name])
        .current_dir(root.path())
        .env(WRITER, "write")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let path = root.path().join("chain");
    assert!(ordinary_open(&path).is_err());
    let system = import_open(&path).expect("explicit NCSP recovery must reach its marker");
    let ledger = LedgerContract::new();
    let genesis = system.genesis_block().hash();
    assert!(has_incomplete_ncsp_import(&system.store()));
    {
        let view = system.try_read_snapshot().unwrap();
        assert_eq!(
            ledger.get_block_hash_by_index(&view, 0).unwrap(),
            Some(genesis)
        );
        assert!(ledger.current_index(&view).is_err());
        assert_eq!(read_local_root_cursor(&view).unwrap(), Some(CUTOFF));
    }
    // The real row remains on disk. An incomplete chain must never claim
    // that progress through getstateheight or through the active trie.
    assert_eq!(
        system.state_store_typed().unwrap().unwrap().root_indices(),
        (None, None)
    );
    assert_eq!(
        system.state_commit_handlers().unwrap().current_root_index(),
        None
    );

    // Opening alone never erases data. Only the bound importer can start over.
    prepare_import(&system, false).unwrap();
    assert!(has_incomplete_ncsp_import(&system.store()));
    assert_eq!(
        ledger
            .get_block_hash_by_index(&system.try_read_snapshot().unwrap(), 0)
            .unwrap(),
        None
    );
    rollback_incomplete_ncsp_import(&system);
    assert!(!has_incomplete_ncsp_import(&system.store()));
    assert_eq!(
        ledger
            .current_hash(&system.try_read_snapshot().unwrap())
            .unwrap(),
        genesis
    );
    assert_eq!(
        system.state_store_typed().unwrap().unwrap().root_indices(),
        (Some(0), None)
    );
    system.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_mdbx_import_refuses_unknown_or_truncated_recovery_markers() {
    let dir = tempfile::tempdir().unwrap();
    for (id, marker) in [vec![2], vec![2; 32], vec![2; 34], vec![3; 33]]
        .into_iter()
        .enumerate()
    {
        let path = dir.path().join(id.to_string());
        {
            let store = provider(&path).get_store("").unwrap();
            write_import_marker(&store, marker.clone()).unwrap();
        }
        let error = import_open(&path)
            .err()
            .expect("reject unknown recovery marker");
        assert!(
            error
                .to_string()
                .contains("unrecognized NCSP import marker"),
            "{error:#}"
        );
        let current = provider(&path).get_store("").unwrap();
        assert_eq!(
            recovery::marker(&current).unwrap().unwrap().value(),
            marker.as_slice()
        );
    }
}
