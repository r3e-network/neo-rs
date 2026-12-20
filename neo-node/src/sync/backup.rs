//! Consistent storage backups taken from the running node.
//!
//! A backup is a directory that holds one consistent snapshot copy per store
//! the node has open, plus a [`BACKUP_MANIFEST`] naming the stores and the
//! block range the copy was taken in. MDBX produces each copy atomically while
//! the node keeps running, so every store is a single point in time. Copying
//! the open directories at file level is not safe. `scripts/restore-backup.sh`
//! puts a backup directory back in place.

use std::{
    fs,
    path::{Path, PathBuf},
};

use neo_primitives::constants::{MAINNET_MAGIC, TESTNET_MAGIC};
use neo_primitives::time_provider::unix_secs;
use neo_storage::persistence::StoreCheckpoint;
use neo_system::NeoSystem;
use tracing::{error, info, warn};

// The console-triggered job below exists only in builds that embed the
// console; the restore drill is the only other user of shared handles.
#[cfg(feature = "admin")]
use parking_lot::Mutex;
#[cfg(feature = "admin")]
use serde_json::{Value, json};
#[cfg(any(feature = "admin", all(test, feature = "full")))]
use std::sync::Arc;
#[cfg(feature = "admin")]
use std::{thread, time::Instant};

/// File that turns a directory of store copies into a restorable backup.
pub(crate) const BACKUP_MANIFEST: &str = "BACKUP_MANIFEST";

/// Schema tag written as the `format` line of the manifest. A restore refuses
/// any other value instead of guessing at the layout.
const MANIFEST_FORMAT: &str = "neo-rs-backup/1";

/// Plain files that sit next to the primary store's database files. RocksDB
/// does not know them, so a checkpoint alone would drop them and the restored
/// node would no longer be able to tell which network the data belongs to.
const STORE_SIDE_FILES: [&str; 3] = [
    crate::startup::NETWORK_METADATA_FILE,
    crate::startup::VERSION_METADATA_FILE,
    crate::ops::schema_version::SCHEMA_METADATA_FILE,
];

/// Outcome of one finished backup.
#[derive(Debug, Clone)]
pub(crate) struct BackupReport {
    /// Directory the backup was written to.
    pub target: PathBuf,
    /// Store copies in the order they were taken.
    pub stores: Vec<StoreCheckpoint>,
    /// Chain height when the copy started.
    pub block_height_at_start: u32,
    /// Chain height when the copy ended. The primary store holds some height
    /// between the two: blocks kept being persisted while it was copied.
    pub block_height_at_end: u32,
}

/// Copies every open store of `system` into the new directory `target`.
///
/// `target` must not exist. The node stays online: each store is flushed to
/// the point RocksDB reports as durable and then checkpointed, one after
/// another, so a later store can contain writes the primary store does not.
/// The derived stores are indexes the node rebuilds from the chain, which
/// makes that skew harmless. On failure `target` is removed, unless the store
/// copies succeeded and only the manifest could not be written; such a
/// directory is reported and left for the operator, because a copy that
/// crossed filesystems can take hours.
pub(crate) fn create_backup(
    system: &NeoSystem,
    storage_path: Option<&str>,
    target: &Path,
) -> Result<BackupReport, String> {
    let target = absolute_target(target)?;
    if target.exists() {
        return Err(format!(
            "backup target {} already exists; a backup is never merged into an existing directory",
            target.display()
        ));
    }

    let height_at_start = system.current_block_index();
    let hash_at_start = system.block_hash_at(height_at_start);
    let stores = match system.store_provider().checkpoint_all(&target) {
        Ok(stores) => stores,
        Err(err) => {
            warn!(
                target: "neo",
                target = %target.display(),
                error = %err,
                "storage backup failed; removing the incomplete directory"
            );
            if let Err(cleanup) = fs::remove_dir_all(&target)
                && cleanup.kind() != std::io::ErrorKind::NotFound
            {
                warn!(
                    target: "neo",
                    target = %target.display(),
                    error = %cleanup,
                    "failed to remove the incomplete backup directory; delete it by hand"
                );
            }
            return Err(format!(
                "failed to checkpoint the node's stores into {}: {err}",
                target.display()
            ));
        }
    };
    let height_at_end = system.current_block_index();

    let primary = primary_store(&stores, storage_path);
    if let Some((_, primary_path)) = primary
        && let Err(err) = copy_store_side_files(storage_path, primary_path)
    {
        warn!(target: "neo", error = %err, "storage marker files were not copied");
    }

    let fields = manifest_fields(
        system,
        &stores,
        primary.map(|(index, _)| stores[index].name.as_str()),
        height_at_start,
        hash_at_start.as_ref().map(ToString::to_string),
        height_at_end,
    );
    write_manifest(&target.join(BACKUP_MANIFEST), &fields).inspect_err(|err| {
        error!(
            target: "neo",
            target = %target.display(),
            error = %err,
            "store copies were written but the backup manifest was not; \
             the directory is not a restorable backup and was left in place"
        );
    })?;

    Ok(BackupReport {
        target,
        stores,
        block_height_at_start: height_at_start,
        block_height_at_end: height_at_end,
    })
}

/// Resolves the backup target to an absolute, lexically normalized path.
///
/// `std::path::absolute` removes `.` and `..` on Windows only; on Unix it only
/// prepends the working directory, so the normalization is done here and the
/// result is the same on every platform. Symbolic links are not resolved: the
/// target does not exist yet.
fn absolute_target(target: &Path) -> Result<PathBuf, String> {
    if target.as_os_str().is_empty() {
        return Err("backup target is empty".to_string());
    }
    let absolute = std::path::absolute(target).map_err(|err| {
        format!(
            "cannot resolve the backup target {}: {err}",
            target.display()
        )
    })?;
    Ok(normalize_lexically(&absolute))
}

/// Removes `.` components and lets `..` cancel the component before it, without
/// touching the filesystem. A leading `..` that has nothing to cancel is kept.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component);
                }
            }
            _ => normalized.push(component),
        }
    }
    normalized
}

/// The store that holds the chain, and the directory its copy landed in.
///
/// That is the store opened at the node's storage path; when no source path
/// matches, the first store is taken, because the node opens its primary store
/// before any service asks for another one.
fn primary_store<'a>(
    stores: &'a [StoreCheckpoint],
    storage_path: Option<&str>,
) -> Option<(usize, &'a Path)> {
    let first = stores
        .first()
        .map(|store| (0, store.checkpoint_path.as_path()));
    let Some(storage_path) = storage_path else {
        return first;
    };
    stores
        .iter()
        .enumerate()
        .find(|(_, store)| same_path(&store.source_path, Path::new(storage_path)))
        .map(|(index, store)| (index, store.checkpoint_path.as_path()))
        .or(first)
}

/// Whether two paths name the same location. Both are made absolute and
/// lexically normalized first, so a relative storage path and an absolute one
/// still match.
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    let resolve = |path: &Path| match std::path::absolute(path) {
        Ok(absolute) => normalize_lexically(&absolute),
        Err(_) => path.to_path_buf(),
    };
    resolve(a) == resolve(b)
}

fn copy_store_side_files(storage_path: Option<&str>, primary_copy: &Path) -> Result<(), String> {
    let source = storage_path
        .map(Path::new)
        .ok_or_else(|| "the node runs without a storage path".to_string())?;
    let mut copied = 0;
    for name in STORE_SIDE_FILES {
        let from = source.join(name);
        if !from.exists() {
            continue;
        }
        fs::copy(&from, primary_copy.join(name))
            .map(|_| copied += 1)
            .map_err(|err| format!("failed to copy {}: {err}", from.display()))?;
    }
    if copied > 0 {
        info!(
            target: "neo",
            files = copied,
            "storage marker files added to the backup"
        );
    }
    Ok(())
}

/// Network label shared by the backup manifest and the admin console.
pub(crate) fn network_name(magic: u32) -> &'static str {
    match magic {
        MAINNET_MAGIC => "mainnet",
        TESTNET_MAGIC => "testnet",
        _ => "privatenet",
    }
}

/// Lines of the manifest, in the order they are written. `primary_store`
/// names the copy that holds the chain; it is empty when no store is.
fn manifest_fields(
    system: &NeoSystem,
    stores: &[StoreCheckpoint],
    primary_store: Option<&str>,
    height_at_start: u32,
    hash_at_start: Option<String>,
    height_at_end: u32,
) -> Vec<(String, String)> {
    let settings = system.settings();
    let mut fields = vec![
        ("format".to_string(), MANIFEST_FORMAT.to_string()),
        (
            "created_at".to_string(),
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        ),
        ("created_at_unix".to_string(), unix_secs().to_string()),
        (
            "node_version".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
        (
            "network".to_string(),
            network_name(settings.network).to_string(),
        ),
        ("network_magic".to_string(), settings.network.to_string()),
        (
            "block_height_at_start".to_string(),
            height_at_start.to_string(),
        ),
        ("block_height_at_end".to_string(), height_at_end.to_string()),
        (
            "block_hash_at_start".to_string(),
            hash_at_start.unwrap_or_default(),
        ),
        (
            "stores".to_string(),
            stores
                .iter()
                .map(|store| store.name.as_str())
                .collect::<Vec<_>>()
                .join(","),
        ),
        (
            "primary_store".to_string(),
            primary_store.unwrap_or_default().to_string(),
        ),
    ];
    fields.extend(stores.iter().map(|store| {
        (
            format!("store.{}", store.name),
            store.source_path.to_string_lossy().into_owned(),
        )
    }));
    fields
}

/// Writes `key=value` lines with a trailing newline.
///
/// The manifest is plain text on purpose: a restore has to read it with
/// nothing but a shell. A key or value that contains a newline would silently
/// add a line, so such an entry is rejected.
fn write_manifest(path: &Path, fields: &[(String, String)]) -> Result<(), String> {
    let mut text = String::new();
    for (key, value) in fields {
        if key.is_empty() || key.contains(['=', '\n', '\r']) || value.contains(['\n', '\r']) {
            return Err(format!(
                "manifest entry '{key}' cannot be written as one key=value line"
            ));
        }
        text.push_str(key);
        text.push('=');
        text.push_str(value);
        text.push('\n');
    }
    fs::write(path, text).map_err(|err| format!("failed to write {}: {err}", path.display()))
}

/// Reads a manifest written by [`write_manifest`]. Later lines win, as a
/// restore script reading the file line by line would let them. Only the
/// restore drill reads it back; the node itself only writes manifests.
#[cfg(test)]
pub(crate) fn read_manifest(
    path: &Path,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let text = fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    let mut fields = std::collections::BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("{} holds a line without '=': {line}", path.display()))?;
        fields.insert(key.to_string(), value.to_string());
    }
    let format = fields.get("format");
    if format.map(String::as_str) != Some(MANIFEST_FORMAT) {
        return Err(format!(
            "{} is not a neo-rs backup manifest (format={})",
            path.display(),
            format.map(String::as_str).unwrap_or("<missing>")
        ));
    }
    Ok(fields)
}

/// Reports the state of the node's backup job to the admin console.
///
/// Only one backup runs at a time: two concurrent copies of the same stores
/// would double the I/O load on a live node for no gain. A request that
/// arrives while one is running is refused, not queued, so the operator sees
/// the refusal immediately.
#[cfg(feature = "admin")]
#[derive(Clone)]
pub(crate) struct BackupController {
    state: Arc<Mutex<BackupJob>>,
    system: Arc<NeoSystem>,
    storage_path: Option<String>,
}

/// What the last or current backup did.
#[cfg(feature = "admin")]
#[derive(Clone)]
struct BackupJob {
    phase: &'static str,
    target: Option<PathBuf>,
    stores: Vec<String>,
    block_height_at_start: Option<u32>,
    block_height_at_end: Option<u32>,
    block_hash_at_start: Option<String>,
    started_at_unix: Option<u64>,
    elapsed_ms: Option<u128>,
    error: Option<String>,
}

#[cfg(feature = "admin")]
impl Default for BackupJob {
    fn default() -> Self {
        Self {
            phase: "idle",
            target: None,
            stores: Vec::new(),
            block_height_at_start: None,
            block_height_at_end: None,
            block_hash_at_start: None,
            started_at_unix: None,
            elapsed_ms: None,
            error: None,
        }
    }
}

#[cfg(feature = "admin")]
impl BackupController {
    pub(crate) fn new(system: Arc<NeoSystem>, storage_path: Option<String>) -> Self {
        Self {
            state: Arc::new(Mutex::new(BackupJob::default())),
            system,
            storage_path,
        }
    }

    /// Starts a backup of the node into the absolute directory `target` and
    /// returns the running job. The copy itself runs on a dedicated thread:
    /// a checkpoint of a large store takes minutes, which must not block a
    /// request worker or an actor.
    pub(crate) fn start(&self, target: &str) -> Result<Value, String> {
        let target = absolute_target(Path::new(target.trim()))?;
        let mut job = self.state.lock();
        if job.phase == "running" {
            let running_target = job
                .target
                .as_ref()
                .map(|target| target.display().to_string());
            return Err(format!(
                "a backup into {} is already running",
                running_target.as_deref().unwrap_or("<unknown>")
            ));
        }
        if target.exists() {
            return Err(format!(
                "backup target {} already exists; a backup is never merged into an existing directory",
                target.display()
            ));
        }

        *job = BackupJob {
            phase: "running",
            target: Some(target.clone()),
            block_height_at_start: Some(self.system.current_block_index()),
            started_at_unix: Some(unix_secs()),
            ..BackupJob::default()
        };
        let spawned = thread::Builder::new()
            .name("storage-backup".to_string())
            .spawn({
                let state = Arc::clone(&self.state);
                let system = Arc::clone(&self.system);
                let storage_path = self.storage_path.clone();
                move || run_backup_job(state, system, storage_path.as_deref(), target)
            });
        if let Err(err) = spawned {
            job.phase = "failed";
            job.error = Some(format!("failed to start the backup thread: {err}"));
            return Err(format!("failed to start the backup thread: {err}"));
        }
        Ok(status_json(&job, &self.storage_path))
    }

    /// Current job state as the console renders it.
    pub(crate) fn status(&self) -> Value {
        status_json(&self.state.lock(), &self.storage_path)
    }
}

#[cfg(feature = "admin")]
fn run_backup_job(
    state: Arc<Mutex<BackupJob>>,
    system: Arc<NeoSystem>,
    storage_path: Option<&str>,
    target: PathBuf,
) {
    let started = Instant::now();
    let outcome = create_backup(&system, storage_path, &target);
    let mut job = state.lock();
    job.elapsed_ms = Some(started.elapsed().as_millis());
    match outcome {
        Ok(report) => {
            info!(
                target: "neo",
                backup = %report.target.display(),
                stores = report.stores.len(),
                block_height_at_start = report.block_height_at_start,
                block_height_at_end = report.block_height_at_end,
                elapsed_ms = job.elapsed_ms.unwrap_or_default(),
                "storage backup written"
            );
            job.phase = "done";
            job.stores = report.stores.into_iter().map(|store| store.name).collect();
            job.block_height_at_start = Some(report.block_height_at_start);
            job.block_height_at_end = Some(report.block_height_at_end);
            job.block_hash_at_start = system
                .block_hash_at(report.block_height_at_start)
                .map(|hash| hash.to_string());
        }
        Err(err) => {
            error!(
                target: "neo",
                backup = %target.display(),
                error = %err,
                "storage backup failed"
            );
            job.phase = "failed";
            job.error = Some(err);
        }
    }
}

#[cfg(feature = "admin")]
fn status_json(job: &BackupJob, storage_path: &Option<String>) -> Value {
    let stores: Vec<&str> = job.stores.iter().map(String::as_str).collect();
    json!({
        "state": job.phase,
        "storage_path": storage_path,
        "target": job.target,
        "stores": stores,
        "block_height_at_start": job.block_height_at_start,
        "block_height_at_end": job.block_height_at_end,
        "block_hash_at_start": job.block_hash_at_start,
        "started_at_unix": job.started_at_unix,
        "elapsed_ms": job.elapsed_ms,
        "error": job.error,
        "manifest": BACKUP_MANIFEST,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_protocol::ProtocolSettings;
    use tempfile::TempDir;

    #[test]
    fn manifest_round_trips_and_rejects_other_formats() {
        let tmp = TempDir::new().expect("tempdir");
        let path = tmp.path().join(BACKUP_MANIFEST);
        let fields = vec![
            ("format".to_string(), MANIFEST_FORMAT.to_string()),
            (
                "store.Data LevelDB".to_string(),
                "C:\\nodes\\Data LevelDB".to_string(),
            ),
        ];
        write_manifest(&path, &fields).expect("write manifest");

        let read = read_manifest(&path).expect("read manifest");
        assert_eq!(
            read.get("store.Data LevelDB").unwrap(),
            "C:\\nodes\\Data LevelDB"
        );

        fs::write(&path, "format=something-else/7\n").expect("overwrite");
        assert!(
            read_manifest(&path).is_err(),
            "a foreign manifest is refused"
        );

        fs::write(&path, "format=neo-rs-backup/1\nnot a pair\n").expect("overwrite");
        assert!(read_manifest(&path).is_err(), "a broken line is refused");
    }

    #[test]
    fn manifest_refuses_values_that_would_add_a_line() {
        let tmp = TempDir::new().expect("tempdir");
        let path = tmp.path().join(BACKUP_MANIFEST);
        let fields = vec![
            ("format".to_string(), MANIFEST_FORMAT.to_string()),
            ("stores".to_string(), "Data\nformat=other".to_string()),
        ];
        assert!(write_manifest(&path, &fields).is_err());
        assert!(!path.exists(), "a refused manifest is not written");
    }

    #[tokio::test]
    async fn backup_target_must_be_new_and_resolves_to_an_absolute_path() {
        let tmp = TempDir::new().expect("tempdir");
        let target = tmp.path().join("does-not-exist").join("..").join("backup");
        let resolved = absolute_target(&target).expect("resolve target");
        assert!(resolved.is_absolute());
        assert!(!resolved.to_string_lossy().contains(".."), "{resolved:?}");
        assert!(absolute_target(Path::new("")).is_err());

        let taken = tmp.path().join("taken");
        fs::create_dir(&taken).expect("mkdir");
        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
        let err = create_backup(&system, None, &taken).expect_err("existing target");
        assert!(err.contains("already exists"), "unexpected error: {err}");
        system.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn store_without_checkpoint_support_reports_the_backend() {
        let tmp = TempDir::new().expect("tempdir");
        let system = NeoSystem::new(ProtocolSettings::default(), None, None).expect("system");
        let err = create_backup(&system, None, &tmp.path().join("backup")).expect_err("no backend");
        assert!(
            err.contains("failed to checkpoint"),
            "unexpected error: {err}"
        );
        assert!(
            !tmp.path().join("backup").exists(),
            "a refused backup leaves no directory behind"
        );
        system.shutdown().await.expect("shutdown");
    }

    #[test]
    fn network_names_follow_the_console() {
        assert_eq!(network_name(MAINNET_MAGIC), "mainnet");
        assert_eq!(network_name(TESTNET_MAGIC), "testnet");
        assert_eq!(network_name(1), "privatenet");
    }

    /// Same path given relative and absolute, as the node sees it (relative
    /// storage path from the profile) and as the provider records it.
    #[test]
    fn primary_store_matches_the_storage_path_however_it_is_spelled() {
        let stores = vec![StoreCheckpoint {
            name: "other".to_string(),
            source_path: PathBuf::from("other"),
            checkpoint_path: PathBuf::from("backup/other"),
        }];
        assert_eq!(
            primary_store(&stores, None).map(|(index, _)| index),
            Some(0)
        );
        assert_eq!(primary_store(&[], Some("x")), None, "no store, no primary");

        let cwd_relative = Path::new("sub/../other");
        assert!(same_path(
            cwd_relative,
            &std::path::absolute("other").expect("absolute")
        ));
        assert!(!same_path(Path::new("a"), Path::new("ab")));
    }
}

/// Backup and restore drill on a node backed by real RocksDB stores. It takes
/// the same steps as `neo-node --backup-dir` and `scripts/restore-backup.sh`:
/// copy every store of a running node, put the copies in a new place, and boot
/// a node on them.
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
        let provider = select_store_provider(Some("mdbx"), config).expect("mdbx provider");
        NeoSystem::new(
            settings.clone(),
            provider.map(Arc::from),
            Some(path_text(path)),
        )
        .expect("open node")
    }

    /// Commits one row to `store` and returns the key it was written under.
    fn commit_row(store: &Arc<dyn Store>, key: u8) -> Vec<u8> {
        let key = vec![key];
        let mut snapshot = store.snapshot();
        let snapshot = Arc::get_mut(&mut snapshot).expect("exclusive snapshot");
        snapshot
            .put_sync(key.clone(), vec![0x11])
            .expect("stage row");
        snapshot.try_commit().expect("commit row");
        key
    }

    /// The `cp -a` of the restore script, for one store directory.
    fn copy_tree(from: &Path, to: &Path) {
        fs::create_dir_all(to).expect("create directory");
        for entry in fs::read_dir(from).expect("read directory") {
            let entry = entry.expect("directory entry");
            let target = to.join(entry.file_name());
            if entry.file_type().expect("file type").is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).expect("copy file");
            }
        }
    }

    #[tokio::test]
    async fn backup_restores_into_a_node_that_boots_on_it() {
        let tmp = TempDir::new().expect("tempdir");
        let settings = ProtocolSettings::default();
        let live = tmp.path().join("live");
        let logs = tmp.path().join("ApplicationLogs");
        fs::create_dir(&live).expect("live directory");
        check_storage_network(&path_text(&live), settings.network, false)
            .expect("write storage markers");

        let system = open_node(&settings, &live);
        let genesis = system.block_hash_at(0).expect("genesis hash");
        let logs_store = system
            .store_provider()
            .get_store(&path_text(&logs))
            .expect("derived store");
        let kept = commit_row(&logs_store, 0x01);

        let target = tmp.path().join("backup");
        let report = create_backup(&system, Some(&path_text(&live)), &target).expect("backup");
        let written_after = commit_row(&logs_store, 0x02);

        let names: Vec<&str> = report
            .stores
            .iter()
            .map(|store| store.name.as_str())
            .collect();
        assert_eq!(names, vec!["live", "ApplicationLogs"]);
        assert_eq!(report.block_height_at_start, 0);
        assert_eq!(report.block_height_at_end, 0);
        let manifest = read_manifest(&target.join(BACKUP_MANIFEST)).expect("manifest");
        for (key, value) in [
            ("format", MANIFEST_FORMAT),
            ("stores", "live,ApplicationLogs"),
            ("primary_store", "live"),
            ("network_magic", &settings.network.to_string()),
            ("block_height_at_start", "0"),
            ("block_hash_at_start", &genesis.to_string()),
        ] {
            assert_eq!(manifest.get(key).map(String::as_str), Some(value), "{key}");
        }
        assert_eq!(
            manifest.get("store.live").map(String::as_str),
            Some(path_text(&live).as_str()),
            "the manifest names where each copy came from"
        );

        // The marker files travel with the chain store's copy, so the restored
        // node can still tell which network the data belongs to.
        let chain_copy = &report.stores[0].checkpoint_path;
        assert_eq!(
            fs::read_to_string(chain_copy.join("network.meta")).expect("network marker"),
            settings.network.to_string()
        );

        system.shutdown().await.expect("shutdown");
        drop(logs_store);

        // Restore: the copies go to a new location and a node boots on them.
        let restored = tmp.path().join("restored");
        copy_tree(chain_copy, &restored.join("live"));
        copy_tree(
            &report.stores[1].checkpoint_path,
            &restored.join("ApplicationLogs"),
        );
        let restored_live = restored.join("live");
        check_storage_network(&path_text(&restored_live), settings.network, true)
            .expect("restored markers validate");

        let restored_system = open_node(&settings, &restored_live);
        assert_eq!(restored_system.current_block_index(), 0);
        assert_eq!(restored_system.block_hash_at(0), Some(genesis));
        let restored_logs = restored_system
            .store_provider()
            .get_store(&path_text(&restored.join("ApplicationLogs")))
            .expect("restored derived store");
        assert_eq!(restored_logs.snapshot().try_get(&kept), Some(vec![0x11]));
        assert_eq!(
            restored_logs.snapshot().try_get(&written_after),
            None,
            "a write made after the backup is not in the copy"
        );
        restored_system.shutdown().await.expect("shutdown");
    }

    #[cfg(feature = "mdbx")]
    #[tokio::test]
    async fn mdbx_backup_restores_into_a_node_that_boots_on_it() {
        let tmp = TempDir::new().expect("tempdir");
        let settings = ProtocolSettings::default();
        let live = tmp.path().join("live_mdbx");
        fs::create_dir(&live).expect("live mdbx directory");
        check_storage_network(&path_text(&live), settings.network, false)
            .expect("write storage markers");

        let open_mdbx_node = |path: &Path| {
            let config = StorageConfig {
                path: path.to_path_buf(),
                ..Default::default()
            };
            let provider = select_store_provider(Some("mdbx"), config).expect("mdbx provider");
            NeoSystem::new(
                settings.clone(),
                provider.map(Arc::from),
                Some(path_text(path)),
            )
            .expect("open mdbx node")
        };

        let system = open_mdbx_node(&live);
        let genesis = system.block_hash_at(0).expect("genesis hash");

        // Live measurement uses the open StoreProvider (MDBX forbids opening
        // the same environment twice in one process).
        let live_stat =
            crate::ops::store_stat::measure(&system, Some(&path_text(&live))).expect("live mdbx stat");
        assert_eq!(live_stat.stores.len(), 1);
        assert!(live_stat.stores[0].entries > 0);

        let target = tmp.path().join("backup_mdbx");
        let report = create_backup(&system, Some(&path_text(&live)), &target).expect("mdbx backup");
        assert_eq!(report.stores.len(), 1);
        assert_eq!(report.block_height_at_start, 0);

        let chain_copy = report.stores[0].checkpoint_path.clone();
        // Verify offline read-only `--db-stat` auto-detects the hybrid MDBX checkpoint.
        let offline_stat =
            crate::ops::store_stat::measure_read_only(&path_text(&chain_copy)).expect("offline db-stat");
        assert_eq!(offline_stat.stores.len(), 1);
        assert_eq!(offline_stat.stores[0].entries, live_stat.stores[0].entries);

        system.shutdown().await.expect("shutdown live mdbx");

        let restored = tmp.path().join("restored_mdbx");
        copy_tree(&chain_copy, &restored);
        check_storage_network(&path_text(&restored), settings.network, true)
            .expect("restored mdbx markers validate");

        let restored_system = open_mdbx_node(&restored);
        assert_eq!(restored_system.current_block_index(), 0);
        assert_eq!(restored_system.block_hash_at(0), Some(genesis));
        restored_system.shutdown().await.expect("shutdown restored");
    }
}
