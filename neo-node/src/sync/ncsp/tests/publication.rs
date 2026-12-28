//! Faults at the plugin and publication barriers must reach NCSP callers.

use super::*;
use neo_rpc_server::tokens_tracker::{TokensTrackerService, TokensTrackerSettings};
use neo_storage::persistence::{
    SeekDirection, StoreSnapshot, providers::MemoryStore, read_only_store::ReadOnlyStore,
    store::OnNewSnapshotDelegate, write_store::WriteStore,
};
use neo_storage::{StorageError, StorageItem, StorageKey, StorageResult};
use std::sync::atomic::{AtomicBool, Ordering};

/// A memory store which advertises durable writes, then fails at a chosen
/// barrier. Keep the ordinary snapshot and transaction paths intact.
struct FlushStore {
    inner: Arc<dyn Store>,
    barrier: Barrier,
    saw_marker: AtomicBool,
    failed: AtomicBool,
}

enum Barrier {
    FirstIndexWrite,
    ClearImportMarker,
}

impl FlushStore {
    fn new(barrier: Barrier) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(MemoryStore::new()),
            barrier,
            saw_marker: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        })
    }
}

struct TestProvider(Arc<FlushStore>);

impl StoreProvider for TestProvider {
    fn name(&self) -> &str {
        "publication-test"
    }

    fn get_store(&self, _: &str) -> StorageResult<Arc<dyn Store>> {
        Ok(self.0.clone())
    }
}

impl ReadOnlyStoreGeneric<StorageKey, StorageItem> for FlushStore {
    fn try_get(&self, key: &StorageKey) -> Option<StorageItem> {
        self.inner.try_get(key)
    }
    fn find(
        &self,
        start: Option<&StorageKey>,
        direction: SeekDirection,
    ) -> Box<dyn Iterator<Item = (StorageKey, StorageItem)> + '_> {
        self.inner.find(start, direction)
    }
}

impl ReadOnlyStore for FlushStore {}

impl WriteStore<Vec<u8>, Vec<u8>> for FlushStore {
    fn delete(&mut self, _: Vec<u8>) -> StorageResult<()> {
        Err(StorageError::invalid_operation(
            "expected a snapshot delete",
        ))
    }
    fn put(&mut self, _: Vec<u8>, _: Vec<u8>) -> StorageResult<()> {
        Err(StorageError::invalid_operation("expected a snapshot write"))
    }
}

impl Store for FlushStore {
    fn snapshot(&self) -> Arc<dyn StoreSnapshot> {
        self.inner.snapshot()
    }
    fn on_new_snapshot(&self, handler: OnNewSnapshotDelegate) {
        self.inner.on_new_snapshot(handler);
    }
    fn supports_durable_writes(&self) -> bool {
        true
    }
    fn try_flush_durable(&self) -> StorageResult<()> {
        if matches!(self.barrier, Barrier::ClearImportMarker) {
            if has_incomplete_ncsp_import(&self.inner) {
                self.saw_marker.store(true, Ordering::SeqCst);
                return Ok(());
            }
            if !self.saw_marker.load(Ordering::SeqCst) {
                return Ok(());
            }
        } else if self
            .inner
            .snapshot()
            .find(None::<&Vec<u8>>, SeekDirection::Forward)
            .next()
            .is_none()
        {
            return Ok(());
        }
        if !self.failed.swap(true, Ordering::SeqCst) {
            return Err(StorageError::CommitFailed("test flush failure".into()));
        }
        Ok(())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn package(path: &std::path::Path) -> (Arc<NeoSystem>, ProtocolSettings) {
    isolate_ncsp_trust_env();
    let (mut settings, key, address) = make_single_validator_settings();
    settings.max_traceable_blocks = 16;
    let (src, _) = build_hybrid_chain(&settings, &key, address);
    export_ncsp_v3(
        src.store().as_ref(),
        src.store().as_ref(),
        None,
        &settings,
        ExportNcspV3Options {
            cutoff_height: 60,
            tip_height: 60,
            traceable_window: None,
            zstd_level: 1,
            token_holder_hints: Vec::new(),
        },
        path,
    )
    .unwrap();
    (src, settings)
}

#[tokio::test]
async fn plugin_flush_error_prevents_checkpoint_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("flush.ncsp");
    let (src, settings) = package(&path);
    let dst = make_test_system(settings);
    let store = FlushStore::new(Barrier::FirstIndexWrite);
    let tracker = Arc::new(TokensTrackerService::new(
        TokensTrackerSettings {
            network: dst.settings().network,
            db_path: String::new(),
            track_history: true,
            max_results: 1000,
            enabled_trackers: vec!["NEP-17".to_string()],
            retention_blocks: None,
            max_transfers_per_account: None,
            exception_policy: neo_primitives::UnhandledExceptionPolicy::StopNode,
        },
        store.clone(),
    ));
    dst.add_service::<TokensTrackerService, _>(tracker.clone())
        .unwrap();

    let history = || {
        let cache = neo_storage::persistence::StoreCache::new_from_snapshot(dst.store().snapshot());
        neo_system::snapshot_history::SnapshotHistory::read(&cache).unwrap()
    };
    let err = import_ncsp_file(&dst, &path).expect_err("a failed index flush cannot publish");
    assert!(store.failed.load(Ordering::SeqCst));
    assert!(
        format!("{err:#}").contains("flush NCSP TokensTracker"),
        "{err:#}"
    );
    assert!(
        LedgerContract::new()
            .get_block_hash_by_index(&dst.store_cache(), 60)
            .unwrap()
            .is_none()
    );
    assert_eq!(tracker.last_indexed_height(), None);
    assert!(history().is_none());
    super::assert_live_root_indices(&dst, 0);
    assert_eq!(import_ncsp_file(&dst, &path).unwrap().final_height, 60);
    super::assert_live_root_indices(&dst, 60);
    assert_eq!(tracker.last_indexed_height(), Some(60));
    assert_eq!(history().unwrap().height, 60);
    dst.shutdown().await.unwrap();
    src.shutdown().await.unwrap();
}

#[tokio::test]
async fn final_flush_error_does_not_announce_completion() {
    // Tracing caches callsite interest across threads. A concurrent import
    // without a subscriber can suppress the positive control's event.
    if !super::super::indexed::isolated_plugin_test(
        "sync::ncsp::tests::publication::final_flush_error_does_not_announce_completion",
        |_| {},
    ) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("clear.ncsp");
    let (src, settings) = package(&path);
    let store = FlushStore::new(Barrier::ClearImportMarker);
    let dst = test_system_with_provider(
        settings.clone(),
        false,
        Arc::new(TestProvider(store.clone())),
    );

    // Capture only this synchronous import and verify the positive control too.
    let output = tmp.path().join("import.log");
    let log = std::fs::File::create(&output).unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || log.try_clone().unwrap())
        .finish();
    let trace = tracing::Dispatch::new(subscriber);
    let run = |node| tracing::dispatcher::with_default(&trace, || import_ncsp_file(node, &path));
    let err = run(&dst).expect_err("publication flush failed");
    assert!(store.failed.load(Ordering::SeqCst));
    assert!(format!("{err:#}").contains("test flush failure"), "{err:#}");
    let completed = || {
        std::fs::read_to_string(&output)
            .unwrap()
            .contains("completed verifiable")
    };
    assert!(!completed(), "premature success log");
    let control = make_test_system(settings);
    assert_eq!(run(&control).unwrap().final_height, 60);
    assert!(
        completed(),
        "a successful import must emit its completion event"
    );
    control.shutdown().await.unwrap();
    dst.shutdown().await.unwrap();
    src.shutdown().await.unwrap();
}

#[tokio::test]
async fn ncsp_publication_applies_unknown_hardfork_at_the_restored_height() {
    use neo_execution::PolicyContract;
    use neo_storage::persistence::StoreCache;
    use neo_system::snapshot_history::{SnapshotHistory, ncsp_import_sentinel_key};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gate.ncsp");
    let (source, settings) = package(&path);
    let target = make_test_system(settings);
    assert_eq!(import_ncsp_file(&target, &path).unwrap().final_height, 60);
    let receipt = SnapshotHistory::read(&target.try_read_snapshot().unwrap())
        .unwrap()
        .unwrap();
    let schedule = StorageKey::new(
        PolicyContract::ID,
        [
            vec![PolicyContract::PREFIX_HARDFORK],
            b"HF_Future_Test".to_vec(),
        ]
        .concat(),
    );
    // Exercise the publication barrier with synthetic policy heights. No
    // mutated row is presented to the package verifier as authenticated.
    for (activation, allowed) in [(61u8, true), (60, false), (59, false)] {
        let mut writer = StoreCache::new_from_store(target.store(), false);
        writer.delete(SnapshotHistory::key());
        writer.update(ncsp_import_sentinel_key(), StorageItem::from_bytes(vec![1]));
        writer.update(schedule.clone(), StorageItem::from_bytes(vec![activation]));
        writer.try_commit().unwrap();
        drop(writer);
        let result = crate::sync::ncsp::history::publish(&target, &receipt);
        if allowed {
            result.unwrap();
        } else {
            let err = result.unwrap_err();
            assert!(
                err.to_string().contains("unsupported on-chain hardfork"),
                "{err:#}"
            );
        }
        assert_eq!(has_incomplete_ncsp_import(&target.store()), !allowed);
        assert_eq!(
            SnapshotHistory::read(&target.try_read_snapshot().unwrap())
                .unwrap()
                .is_some(),
            allowed
        );
    }
    target.shutdown().await.unwrap();
    source.shutdown().await.unwrap();
}
