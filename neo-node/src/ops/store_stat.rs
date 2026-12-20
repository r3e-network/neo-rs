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

use neo_execution::native::ledger_contract::{
    LedgerContract, PREFIX_BLOCK, PREFIX_BLOCK_HASH, PREFIX_CURRENT_BLOCK, PREFIX_TRANSACTION,
};
#[cfg(any(feature = "admin", all(test, feature = "full")))]
use neo_system::NeoSystem;
use neo_system::state_service::record_schema;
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

#[cfg(feature = "mdbx")]
use neo_storage::persistence::StoreProvider;
#[cfg(feature = "mdbx")]
use neo_storage::persistence::providers::{MdbxConfig, MdbxStoreProvider};
#[cfg(feature = "mdbx")]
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
    /// Size of the hot `mdbx.dat` file when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mdbx_bytes: Option<u64>,
    /// Size of the cold `static/` segment directory when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_bytes: Option<u64>,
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
                .is_some_and(|path| crate::sync::backup::same_path(&store.source_path, Path::new(path)))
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
#[cfg(feature = "mdbx")]
pub(crate) fn measure_read_only(path: &str) -> Result<StoreSizesReport, String> {
    let started = Instant::now();
    let config = StorageConfig {
        path: path.into(),
        read_only: true,
        ..Default::default()
    };
    let store = MdbxStoreProvider::new(MdbxConfig::from_storage_config(config))
        .get_store("")
        .map_err(|err| format!("cannot open the MDBX store at {path} read-only: {err}"))?;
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
    let mdbx_path = source_path.join("mdbx.dat");
    let mdbx_bytes = fs::metadata(&mdbx_path).ok().map(|m| m.len());
    let static_dir = source_path.join("static");
    let static_bytes = if static_dir.is_dir() {
        directory_bytes(&static_dir)
    } else {
        None
    };
    StoreReport {
        name: store_name(source_path),
        path: source_path.to_string_lossy().into_owned(),
        disk_bytes: directory_bytes(source_path),
        mdbx_bytes,
        static_bytes,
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
    neo_execution::native::composition::standard_registry()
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
#[cfg(any(feature = "mdbx", test))]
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
        if store.mdbx_bytes.is_some() || store.static_bytes.is_some() {
            let hot = store
                .mdbx_bytes
                .map_or_else(|| "n/a".to_string(), format_bytes);
            let cold = store
                .static_bytes
                .map_or_else(|| "n/a".to_string(), format_bytes);
            out.push_str(&format!("  tiers: mdbx={hot}, static={cold}\n"));
        }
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
#[cfg(any(feature = "mdbx", test))]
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
mod tests;

/// Measurement drill on a node backed by real RocksDB stores.
#[cfg(all(test, feature = "full"))]
mod drill;
