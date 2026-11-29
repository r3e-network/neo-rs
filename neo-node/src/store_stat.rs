//! Store sizes for operators: what every table of every open store holds.
//!
//! RocksDB keeps a store in one column family, so a table is neither a file nor
//! a column that could be asked for its size. What tells tables apart is the
//! leading key bytes: the contract id and the storage prefix for chain state.
//! A measurement therefore streams every live entry once and groups it by those
//! bytes. That reads the whole store, minutes on a large node, so it only runs
//! when an operator asks for it: `neo-node --db-stat`, which opens the store
//! read-only and starts no node, or the measure button of the admin console.

use std::{fs, path::Path, time::Instant};

use neo_native_contracts::native::ledger_contract::{
    LedgerContract, PREFIX_BLOCK, PREFIX_BLOCK_HASH, PREFIX_CURRENT_BLOCK, PREFIX_TRANSACTION,
};
use neo_state_service::record_schema;
#[cfg(any(feature = "admin", all(test, feature = "full")))]
use neo_system::NeoSystem;
use serde::{Deserialize, Serialize};

// The console-triggered job below exists only in builds that embed the
// console; the RocksDB drill is the only other user of shared handles.
#[cfg(feature = "admin")]
use neo_primitives::time_provider::unix_secs;
#[cfg(feature = "admin")]
use parking_lot::Mutex;
#[cfg(feature = "admin")]
use serde_json::{Value, json};
#[cfg(any(feature = "admin", all(test, feature = "full")))]
use std::sync::Arc;
#[cfg(feature = "admin")]
use std::thread;
#[cfg(all(test, feature = "full"))]
use std::time::Duration;
#[cfg(feature = "admin")]
use tracing::{error, info};

#[cfg(feature = "full")]
use neo_storage::persistence::StoreProvider;
#[cfg(feature = "full")]
use neo_storage::persistence::providers::RocksDBStoreProvider;
#[cfg(feature = "full")]
use neo_storage::persistence::storage::StorageConfig;
use neo_storage::persistence::store::StoreKeySpaceReport;

/// Leading key bytes entries are grouped by: the contract id and the storage
/// prefix that follow it.
const TABLE_PREFIX_LEN: usize = 5;

/// One table of a store: the entries that share their first key bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoreTable {
    /// What the table holds, or its key prefix when that is unknown.
    pub name: String,
    /// Leading key bytes the table was formed by, in hex.
    pub prefix: String,
    /// Live entries.
    pub entries: u64,
    /// Sum of key and value lengths, in bytes.
    pub bytes: u64,
}

/// One measured store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoreReport {
    /// Directory name of the store.
    pub name: String,
    /// Directory the store lives in.
    pub path: String,
    /// Size of the store directory on disk, when it could be read. Not the
    /// same as `bytes`: RocksDB adds index, filter and log files, and its
    /// compression makes the entries smaller on disk, so either can be larger.
    pub disk_bytes: Option<u64>,
    /// Live entries.
    pub entries: u64,
    /// Sum of all key and value lengths, in bytes.
    pub bytes: u64,
    /// Tables, largest first.
    pub tables: Vec<StoreTable>,
}

/// Outcome of one finished measurement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoreSizesReport {
    /// Open stores, in the order the node opened them; the chain store first.
    pub stores: Vec<StoreReport>,
    /// How long streaming the stores took.
    pub elapsed_ms: u128,
}

/// Measures every open store of `system`.
///
/// The scan takes no snapshot, so it pins nothing and writes keep flowing, and
/// it bypasses the block cache, so the working set of the node stays cached.
/// `storage_path` names the store that holds the chain; its tables are the only
/// ones keyed by contract id.
#[cfg(any(feature = "admin", all(test, feature = "full")))]
pub(crate) fn measure(
    system: &NeoSystem,
    storage_path: Option<&str>,
) -> Result<StoreSizesReport, String> {
    let started = Instant::now();
    let sizes = system
        .store_provider()
        .key_space_sizes(TABLE_PREFIX_LEN)
        .map_err(|err| err.to_string())?;

    // The node opens its chain store before any service asks for another one,
    // so the first store stands in when no source path matches.
    let chain_store = sizes
        .iter()
        .position(|store| {
            storage_path
                .is_some_and(|path| crate::backup::same_path(&store.source_path, Path::new(path)))
        })
        .unwrap_or(0);
    let natives = native_contract_names();

    let stores = sizes
        .into_iter()
        .enumerate()
        .map(|(index, store)| {
            let holds_the_chain = index == chain_store;
            store_report(&store.source_path, store.report, holds_the_chain, &natives)
        })
        .collect();

    Ok(StoreSizesReport {
        stores,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

/// Measures the chain store at `path` for `neo-node --db-stat`, which starts no
/// node: it opens the store read-only, so the report can change nothing. A node
/// start is not read-only, it writes its markers, the genesis block and
/// repairs to a store before anything else is read. Derived stores (such as
/// `ApplicationLogs`) are left out here; the console reports every open store.
///
/// A read-only open takes no lock, so a store that a running node holds can be
/// read this way as well. The report is then taken while the node keeps
/// writing, and a compaction during the scan can make it fail.
#[cfg(feature = "full")]
pub(crate) fn measure_read_only(path: &str) -> Result<StoreSizesReport, String> {
    let started = Instant::now();
    let config = StorageConfig {
        path: path.into(),
        read_only: true,
        ..Default::default()
    };
    let store = RocksDBStoreProvider::new(config)
        .get_store("")
        .map_err(|err| format!("cannot open the store at {path} read-only: {err}"))?;
    let sizes = store
        .key_space_sizes(TABLE_PREFIX_LEN)
        .map_err(|err| err.to_string())?;

    Ok(StoreSizesReport {
        stores: vec![store_report(
            Path::new(path),
            sizes,
            true,
            &native_contract_names(),
        )],
        elapsed_ms: started.elapsed().as_millis(),
    })
}

/// Puts one measured store into a report. `holds_the_chain` says whether its
/// entries are keyed by contract id.
fn store_report(
    source_path: &Path,
    sizes: StoreKeySpaceReport,
    holds_the_chain: bool,
    natives: &[(i32, String)],
) -> StoreReport {
    StoreReport {
        name: store_name(source_path),
        path: source_path.to_string_lossy().into_owned(),
        disk_bytes: directory_bytes(source_path),
        entries: sizes.entries,
        bytes: sizes.bytes,
        tables: sizes
            .groups
            .into_iter()
            .map(|group| StoreTable {
                name: table_name(&group.prefix, holds_the_chain, natives),
                prefix: hex(&group.prefix),
                entries: group.entries,
                bytes: group.bytes,
            })
            .collect(),
    }
}

/// Id and name of every native contract, as the chain labels their state.
fn native_contract_names() -> Vec<(i32, String)> {
    neo_native_contracts::native::composition::standard_registry()
        .contracts()
        .map(|contract| (contract.id(), contract.name().to_string()))
        .collect()
}

/// Names a table of `prefix` (its leading key bytes).
///
/// Only the chain store keys its entries by contract id. A native contract's
/// tables are named after it, the state service's after its record groups, a
/// deployed contract's after its id; anything else keeps its key prefix.
fn table_name(prefix: &[u8], holds_the_chain: bool, natives: &[(i32, String)]) -> String {
    if !holds_the_chain || prefix.len() < TABLE_PREFIX_LEN {
        return hex(prefix);
    }
    let (id, rest) = prefix.split_at(4);
    let key_prefix = rest[0];
    let id = i32::from_le_bytes(id.try_into().expect("four id bytes"));

    if let Some((_, name)) = natives.iter().find(|(native_id, _)| *native_id == id) {
        // The ledger's four tables are known; any other native contract has
        // many, and a further prefix only means something to that contract.
        let table = if id == LedgerContract::ID {
            ledger_table(key_prefix)
        } else {
            None
        };
        return match table {
            Some(table) => format!("{name}.{table}"),
            None => format!("{name}.0x{key_prefix:02x}"),
        };
    }
    // The state service keeps its records in the chain store under an id of
    // its own, and names its record groups.
    if id == record_schema::namespace_id() {
        let group = record_schema::record_groups()
            .into_iter()
            .find(|(_, group_prefix)| key_prefix == *group_prefix)
            .map_or_else(
                || format!("0x{key_prefix:02x}"),
                |(group, _)| group.to_string(),
            );
        return format!("State service.{group}");
    }
    if id >= 1 {
        return format!("Contract {id} 0x{key_prefix:02x}");
    }
    hex(prefix)
}

/// What the ledger keeps under a key prefix.
fn ledger_table(prefix: u8) -> Option<&'static str> {
    match prefix {
        PREFIX_BLOCK => Some("Blocks"),
        PREFIX_BLOCK_HASH => Some("Block hashes"),
        PREFIX_TRANSACTION => Some("Transactions"),
        PREFIX_CURRENT_BLOCK => Some("Current block"),
        _ => None,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Names a store after its directory, as the backup manifest does.
fn store_name(source: &Path) -> String {
    source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| source.to_string_lossy().into_owned())
}

/// Sum of the file lengths below `path`. `None` when a directory or file of
/// the tree cannot be read; the files are not opened.
fn directory_bytes(path: &Path) -> Option<u64> {
    fn walk(path: &Path, bytes: &mut u64) -> Option<()> {
        for entry in fs::read_dir(path).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_dir() {
                walk(&entry.path(), bytes)?;
            } else if kind.is_file() {
                *bytes += entry.metadata().ok()?.len();
            }
        }
        Some(())
    }

    let mut bytes = 0;
    walk(path, &mut bytes)?;
    Some(bytes)
}

/// Renders a report for the terminal, as `neo-node --db-stat` prints it.
#[cfg(any(feature = "full", test))]
pub(crate) fn format_report(report: &StoreSizesReport) -> String {
    let mut out = String::new();
    for store in &report.stores {
        let on_disk = store
            .disk_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "an unknown size".to_string());
        out.push_str(&format!(
            "{} ({}): {on_disk} on disk, {} entries, {} of key and value data\n",
            store.name,
            store.path,
            store.entries,
            format_bytes(store.bytes)
        ));
        out.push_str("  TABLE                               ENTRIES          BYTES  SHARE\n");
        for table in &store.tables {
            let share = if store.bytes == 0 {
                0.0
            } else {
                table.bytes as f64 / store.bytes as f64 * 100.0
            };
            out.push_str(&format!(
                "  {:<34}{:>10}  {:>12}  {:>5.1}%\n",
                table.name,
                table.entries,
                format_bytes(table.bytes),
                share
            ));
        }
        out.push('\n');
    }
    out
}

/// A byte count in binary units.
#[cfg(any(feature = "full", test))]
pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Reports the state of the node's store measurement to the admin console.
///
/// Only one measurement runs at a time: two scans of the same stores would
/// double the read load on a live node for no gain. A request that arrives
/// while one is running is refused, not queued.
#[cfg(feature = "admin")]
#[derive(Clone)]
pub(crate) struct StoreStatController {
    state: Arc<Mutex<StatJob>>,
    system: Arc<NeoSystem>,
    storage_path: Option<String>,
}

/// What the last or current measurement did.
#[cfg(feature = "admin")]
#[derive(Clone)]
struct StatJob {
    phase: &'static str,
    started_at_unix: Option<u64>,
    elapsed_ms: Option<u128>,
    error: Option<String>,
    stores: Vec<StoreReport>,
}

#[cfg(feature = "admin")]
impl StoreStatController {
    pub(crate) fn new(system: Arc<NeoSystem>, storage_path: Option<String>) -> Self {
        Self {
            state: Arc::new(Mutex::new(StatJob::idle())),
            system,
            storage_path,
        }
    }

    /// Starts a measurement and returns the running job. The scan itself runs
    /// on a dedicated thread: it reads every store, which must not block a
    /// request worker or an actor.
    pub(crate) fn start(&self) -> Result<Value, String> {
        let mut job = self.state.lock();
        if job.phase == "running" {
            return Err("a store measurement is already running".to_string());
        }

        *job = StatJob {
            phase: "running",
            started_at_unix: Some(unix_secs()),
            ..StatJob::idle()
        };
        let spawned = thread::Builder::new()
            .name("store-stat".to_string())
            .spawn({
                let state = Arc::clone(&self.state);
                let system = Arc::clone(&self.system);
                let storage_path = self.storage_path.clone();
                move || run_stat_job(state, &system, storage_path.as_deref())
            });
        if let Err(err) = spawned {
            job.phase = "failed";
            job.error = Some(format!("failed to start the measurement thread: {err}"));
            return Err(format!("failed to start the measurement thread: {err}"));
        }
        Ok(status_json(&job))
    }

    /// Current job state as the console renders it.
    pub(crate) fn status(&self) -> Value {
        status_json(&self.state.lock())
    }
}

#[cfg(feature = "admin")]
impl StatJob {
    fn idle() -> Self {
        Self {
            phase: "idle",
            started_at_unix: None,
            elapsed_ms: None,
            error: None,
            stores: Vec::new(),
        }
    }
}

#[cfg(feature = "admin")]
fn run_stat_job(state: Arc<Mutex<StatJob>>, system: &NeoSystem, storage_path: Option<&str>) {
    let outcome = measure(system, storage_path);
    let mut job = state.lock();
    match outcome {
        Ok(report) => {
            info!(
                target: "neo",
                stores = report.stores.len(),
                elapsed_ms = report.elapsed_ms,
                "store sizes measured"
            );
            job.phase = "done";
            job.elapsed_ms = Some(report.elapsed_ms);
            job.stores = report.stores;
        }
        Err(err) => {
            error!(target: "neo", error = %err, "store measurement failed");
            job.phase = "failed";
            job.error = Some(err);
        }
    }
}

#[cfg(feature = "admin")]
fn status_json(job: &StatJob) -> Value {
    json!({
        "state": job.phase,
        "started_at_unix": job.started_at_unix,
        "elapsed_ms": job.elapsed_ms,
        "error": job.error,
        "stores": serde_json::to_value(&job.stores).unwrap_or(Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use neo_native_contracts::PREFIX_ACCOUNT;
    use neo_native_contracts::native::{GasToken, NativeContract};

    /// A key of the ledger's table `prefix`.
    fn ledger_key(prefix: u8, tail: u8) -> Vec<u8> {
        let mut key = LedgerContract::ID.to_le_bytes().to_vec();
        key.extend([prefix, tail]);
        key
    }

    #[test]
    fn tables_are_named_after_the_contract_and_its_key_prefix() {
        let natives = native_contract_names();

        // The ledger's four tables are known to the node.
        for (prefix, expected) in [
            (PREFIX_BLOCK, "LedgerContract.Blocks"),
            (PREFIX_BLOCK_HASH, "LedgerContract.Block hashes"),
            (PREFIX_TRANSACTION, "LedgerContract.Transactions"),
            (PREFIX_CURRENT_BLOCK, "LedgerContract.Current block"),
        ] {
            assert_eq!(table_name(&ledger_key(prefix, 1), true, &natives), expected);
        }

        // Any other native contract: its name and the key prefix.
        let mut key = LedgerContract::ID.to_le_bytes().to_vec();
        key.push(0x7F);
        assert_eq!(table_name(&key, true, &natives), "LedgerContract.0x7f");
        let mut gas = GasToken::new().id().to_le_bytes().to_vec();
        gas.push(PREFIX_ACCOUNT);
        assert_eq!(
            table_name(&gas, true, &natives),
            format!("GasToken.0x{PREFIX_ACCOUNT:02x}")
        );

        // A deployed contract is named after its id and the key prefix.
        let mut deployed = 7_i32.to_le_bytes().to_vec();
        deployed.push(0x41);
        assert_eq!(table_name(&deployed, true, &natives), "Contract 7 0x41");

        // The state service keeps its records in the chain store under an id of
        // its own, and names its record groups.
        let trie = record_schema::trie_node_key(&[0xF0]).to_array().to_vec();
        assert_eq!(
            table_name(&trie[..TABLE_PREFIX_LEN], true, &natives),
            "State service.State trie nodes"
        );
        assert_eq!(
            table_name(&record_schema::state_root_record_prefix(), true, &natives),
            "State service.State roots"
        );
        let mut other = record_schema::namespace_id().to_le_bytes().to_vec();
        other.push(0x7F);
        assert_eq!(table_name(&other, true, &natives), "State service.0x7f");

        // Anything else keeps its key prefix: an id that is no native contract
        // of this node (-100), a store that does not key by contract id, a short
        // key.
        let unknown = [0x9C, 0xFF, 0xFF, 0xFF, 0x05];
        assert_eq!(table_name(&unknown, true, &natives), "9cffffff05");
        assert_eq!(
            table_name(&ledger_key(PREFIX_BLOCK, 1), false, &natives),
            "fcffffff0501",
            "a derived store keeps the whole key prefix it was given"
        );
        assert_eq!(table_name(&[0x01, 0x02], true, &natives), "0102");
    }

    #[test]
    fn bytes_are_shown_in_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(3 << 30), "3.0 GiB");
        assert_eq!(format_bytes(1 << 40), "1.0 TiB");
    }

    #[test]
    fn directory_bytes_sum_the_files_below_a_path() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        assert_eq!(directory_bytes(tmp.path()), Some(0), "an empty tree");
        fs::write(tmp.path().join("a"), [0xAA; 10]).expect("file");
        fs::create_dir(tmp.path().join("sub")).expect("dir");
        fs::write(tmp.path().join("sub").join("b"), [0xBB; 5]).expect("file");
        assert_eq!(directory_bytes(tmp.path()), Some(15));
        assert_eq!(
            directory_bytes(&tmp.path().join("missing")),
            None,
            "a path that cannot be read has no size"
        );
    }

    #[test]
    fn report_shares_are_relative_to_the_store() {
        let report = StoreSizesReport {
            stores: vec![StoreReport {
                name: "Data".to_string(),
                path: "Data".to_string(),
                disk_bytes: None,
                entries: 3,
                bytes: 3000,
                tables: vec![
                    StoreTable {
                        name: "LedgerContract.Blocks".to_string(),
                        prefix: "fcffffff05".to_string(),
                        entries: 2,
                        bytes: 2000,
                    },
                    StoreTable {
                        name: "9cffffff05".to_string(),
                        prefix: "9cffffff05".to_string(),
                        entries: 1,
                        bytes: 1000,
                    },
                ],
            }],
            elapsed_ms: 7,
        };
        let text = format_report(&report);
        assert!(
            text.contains("Data (Data): an unknown size on disk, 3 entries"),
            "{text}"
        );
        assert!(text.contains("LedgerContract.Blocks"), "{text}");
        assert!(text.contains("66.7%"), "{text}");
        assert!(text.contains("33.3%"), "{text}");
    }
}

/// Measurement drill on a node backed by real RocksDB stores. It takes the
/// same steps as `neo-node --db-stat` and the console's measure button.
#[cfg(all(test, feature = "full"))]
mod drill {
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
        let transactions =
            table(chain_report, "LedgerContract.Transactions").expect("transactions");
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
            table(&report.stores[0], "LedgerContract.Transactions")
                .is_some_and(|t| t.bytes >= 8192),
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
}
