use super::*;
use crate::startup::{check_storage_network, select_store_provider};
use neo_protocol::ProtocolSettings;
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::{Store, StoreProvider};
use tempfile::TempDir;

fn path_text(path: &Path) -> String {
    path.to_str().expect("utf-8 path").to_string()
}

/// Boots a node whose chain store is `path`, as `startup::run` does.
fn open_node(settings: &ProtocolSettings, path: &Path) -> Arc<NeoSystem> {
    let config = StorageConfig {
        path: path.to_path_buf(),
        ..Default::default()
    };
    let provider = select_store_provider(Some("rocksdb"), config).expect("rocksdb provider");
    NeoSystem::new(
        settings.clone(),
        provider.map(Arc::from),
        Some(path_text(path)),
    )
    .expect("open node")
}

/// Commits one row of `len` value bytes to `store` under `key`.
fn commit_row(store: &Arc<dyn Store>, key: Vec<u8>, len: usize) {
    let mut snapshot = store.snapshot();
    let snapshot = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
    snapshot.put_sync(key, vec![0x11; len]).expect("stage row");
    snapshot.try_commit().expect("commit row");
}

/// `name` of the table of `store`, and whether it came before `after`.
fn table<'a>(store: &'a StoreReport, name: &str) -> Option<&'a StoreTable> {
    store.tables.iter().find(|table| table.name == name)
}

#[tokio::test]
async fn measurement_names_the_tables_and_lists_the_largest_first() {
    let tmp = TempDir::new().expect("tempdir");
    let settings = ProtocolSettings::default();
    let live = tmp.path().join("live");
    let logs = tmp.path().join("ApplicationLogs");
    fs::create_dir(&live).expect("live directory");
    check_storage_network(&path_text(&live), settings.network, false)
        .expect("write storage markers");

    let system = open_node(&settings, &live);
    let chain = system.store();
    let mut tx = LedgerContract::ID.to_le_bytes().to_vec();
    tx.push(PREFIX_TRANSACTION);
    commit_row(&chain, tx, 8192);
    let mut blocks = LedgerContract::ID.to_le_bytes().to_vec();
    blocks.push(PREFIX_BLOCK);
    blocks.push(0xEE);
    commit_row(&chain, blocks, 4096);
    let mut deployed = 7_i32.to_le_bytes().to_vec();
    deployed.push(0x41);
    commit_row(&chain, deployed, 4096);
    let logs_store = system
        .store_provider()
        .get_store(&path_text(&logs))
        .expect("derived store");
    commit_row(&logs_store, vec![0x01], 4096);

    let report = measure(&system, Some(&path_text(&live))).expect("measure");
    let before = store_files(&live);

    let names: Vec<&str> = report
        .stores
        .iter()
        .map(|store| store.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["live", "ApplicationLogs"],
        "stores in open order"
    );
    let chain_report = &report.stores[0];
    assert!(
        chain_report.disk_bytes.is_some_and(|bytes| bytes > 0),
        "the directory has files"
    );
    assert!(chain_report.bytes >= 16384, "{}", chain_report.bytes);
    let transactions = table(chain_report, "LedgerContract.Transactions").expect("transactions");
    assert!(transactions.bytes >= 8192, "{}", transactions.bytes);
    assert_eq!(transactions.prefix, "fcffffff0b");
    // A fresh node has the genesis block under this prefix as well, so the
    // row committed above only sets a lower bound.
    let blocks = table(chain_report, "LedgerContract.Blocks").expect("blocks");
    assert!(blocks.entries >= 1 && blocks.bytes >= 4096, "{blocks:?}");
    assert!(
        table(chain_report, "Contract 7 0x41").is_some_and(|t| t.bytes >= 4096),
        "{:?}",
        chain_report.tables
    );
    // Tables come largest first.
    let bytes: Vec<u64> = chain_report.tables.iter().map(|t| t.bytes).collect();
    assert!(bytes.windows(2).all(|pair| pair[0] >= pair[1]), "{bytes:?}");
    assert!(
        chain_report
            .tables
            .iter()
            .any(|t| t.name == "LedgerContract.Current block")
    );

    // A derived store does not key by contract id.
    let logs_report = &report.stores[1];
    assert_eq!(logs_report.tables.len(), 1);
    assert_eq!(logs_report.tables[0].name, "01");

    system.shutdown().await.expect("shutdown");
    drop((chain, logs_store));

    // With the node gone the same store opens read-only for the report.
    let report = measure_read_only(&path_text(&live)).expect("read-only measure");
    assert_eq!(report.stores.len(), 1, "the chain store only");
    assert_eq!(report.stores[0].name, "live");
    assert!(
        table(&report.stores[0], "LedgerContract.Transactions").is_some_and(|t| t.bytes >= 8192),
        "{:?}",
        report.stores[0].tables
    );
    assert!(
        table(&report.stores[0], "Contract 7 0x41").is_some_and(|t| t.bytes >= 4096),
        "{:?}",
        report.stores[0].tables
    );
    // And the report writes nothing: the directory holds the same files.
    assert_eq!(before, store_files(&live), "the report left files behind");
    assert!(measure_read_only(&path_text(&tmp.path().join("missing"))).is_err());
}

/// Names of the files in a store directory, sorted.
fn store_files(dir: &Path) -> Vec<String> {
    let mut files: Vec<String> = fs::read_dir(dir)
        .expect("read the store directory")
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    files.sort();
    files
}

#[cfg(feature = "admin")]
#[tokio::test]
async fn console_job_measures_once_and_reports_a_refusing_backend() {
    let tmp = TempDir::new().expect("tempdir");
    let settings = ProtocolSettings::default();
    let live = tmp.path().join("live");
    fs::create_dir(&live).expect("live directory");
    check_storage_network(&path_text(&live), settings.network, false)
        .expect("write storage markers");
    let system = open_node(&settings, &live);
    let controller = StoreStatController::new(system.clone(), Some(path_text(&live)));
    assert_eq!(
        controller.status()["state"],
        "idle",
        "nothing was measured yet"
    );

    let started = controller.start().expect("start");
    assert_eq!(started["state"], "running", "{started}");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        let status = controller.status();
        if status["state"] != "running" || Instant::now() > deadline {
            break status;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status["state"], "done", "{status}");
    assert_eq!(status["stores"][0]["name"], "live", "{status}");
    assert!(status["elapsed_ms"].is_u64(), "{status}");
    system.shutdown().await.expect("shutdown");

    let memory = NeoSystem::new(settings, None, None).expect("memory system");
    let controller = StoreStatController::new(memory.clone(), None);
    controller.start().expect("start");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        let status = controller.status();
        if status["state"] != "running" || Instant::now() > deadline {
            break status;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status["state"], "failed", "{status}");
    assert!(
        status["error"]
            .as_str()
            .unwrap_or_default()
            .contains("does not report store sizes"),
        "{status}"
    );
    memory.shutdown().await.expect("shutdown");
}
